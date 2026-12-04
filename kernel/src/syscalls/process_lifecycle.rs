//! Process lifecycle syscalls: fork, clone, execve, exit, wait, sched, time.
//! Extracted from process.rs to keep each module under 1k lines.

use super::errno;
use super::*;
use crate::task::process::FileDescriptor;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Per-CPU cached PID for lock-free sys_getpid.
/// Updated at context switch in prepare_switch with Release ordering.
pub static CURRENT_PID: [AtomicU64; crate::task::scheduler::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::task::scheduler::MAX_CPUS];

/// Per-CPU cached CPU ID for lock-free sys_getcpu.
/// Updated at context switch in prepare_switch with Release ordering.
pub static CURRENT_CPU_ID: [AtomicU32; crate::task::scheduler::MAX_CPUS] =
    [const { AtomicU32::new(0) }; crate::task::scheduler::MAX_CPUS];

pub fn sys_getppid() -> u64 {
    get_current_process().map_or(0, |p| p.parent_id.unwrap_or(0))
}

pub fn sys_uname(buf: *mut UtsName) -> u64 {
    let mut uts = UtsName {
        sysname: [0; 65],
        nodename: [0; 65],
        release: [0; 65],
        version: [0; 65],
        machine: [0; 65],
        domainname: [0; 65],
    };

    let fill = |dest: &mut [u8; 65], src: &str| {
        let bytes = src.as_bytes();
        let len = core::cmp::min(bytes.len(), 64);
        dest[..len].copy_from_slice(&bytes[..len]);
    };

    fill(&mut uts.sysname, "Vahi");
    fill(&mut uts.nodename, "sarga-os");
    fill(&mut uts.release, "0.3.0");
    fill(
        &mut uts.version,
        "SARGA OS Ã¢â‚¬â€ Vahi V5.0 Roadmap Implementation",
    );
    #[cfg(not(target_arch = "aarch64"))]
    fill(&mut uts.machine, "x86_64");
    #[cfg(target_arch = "aarch64")]
    fill(&mut uts.machine, "aarch64");

    if unsafe {
        user_access::copy_to_user(
            buf as *mut u8,
            core::slice::from_raw_parts(
                &uts as *const _ as *const u8,
                core::mem::size_of::<UtsName>(),
            ),
        )
    }
    .is_err()
    {
        return errno::Errno::EFAULT as u64;
    }
    0
}

pub fn sys_exit(status: u64) -> u64 {
    // Resolve the caller per-CPU, like fork/clone: the global CURRENT_PROCESS
    // mirror is rewritten by every context switch on every CPU, so a service
    // thread exiting could be read as PID 1 — spurious "PID 1 exited" panic
    // and SYSTEM HALTED.
    let (parent_pid, clear_tid, child_pid) = match get_current_process() {
        Some(process) => {
            // PID 1 exit is fatal — no init means the system is dead.
            if process.id == 1 {
                panic!(
                    "PID 1 (init) exited with status {}. No init process = system dead.",
                    status
                );
            }
            process
                .exit_code
                .store(status as i32, core::sync::atomic::Ordering::Relaxed);
            if status != 42 {
                crate::println!("[PROCESS] Pid {} exited with status {}", process.id, status);
            }
            (
                process.parent_id,
                *process.clear_child_tid.lock(),
                process.id,
            )
        }
        None => (None, 0, 0),
    };

    // Reparent orphaned children to PID 1 (init reaps them via wait4).
    // If PID 1 doesn't exist yet (very early boot), children become orphans
    // with parent_id = None and will be cleaned up on next wait4(-1).
    {
        let mut table = crate::task::process::PROCESS_TABLE.lock();
        // Collect this process's children before removing it.
        let orphans: Vec<u64> = if let Some(proc) = table.get(&child_pid) {
            proc.children.lock().drain(..).collect()
        } else {
            Vec::new()
        };
        for &orphan_pid in &orphans {
            if let Some(orphan_arc) = table.get_mut(&orphan_pid) {
                if let Some(orphan) = Arc::get_mut(orphan_arc) {
                    orphan.parent_id = Some(1);
                }
            }
        }
        // Remove this process from its parent's children list.
        if let Some(ppid) = parent_pid {
            if let Some(parent) = table.get(&ppid) {
                parent.children.lock().retain(|&p| p != child_pid);
            }
        }
    }

    // Clear child tid and wake futex (for pthread_join)
    if clear_tid != 0 {
        let zero = 0u32;
        let _ = unsafe {
            user_access::copy_to_user(
                clear_tid as *mut u8,
                core::slice::from_raw_parts(&zero as *const _ as *const u8, 4),
            )
        };
        let _ = crate::syscalls::futex::sys_futex(
            clear_tid as *mut u32,
            1,
            1,
            0,
            core::ptr::null_mut(),
            0,
        );
    }

    // Send SIGCHLD to parent process
    if let Some(ppid) = parent_pid {
        // Clone the parent out from under the table guard: raise/route below
        // take per-process locks (I2: never nested under the table).
        let parent = {
            let table = crate::task::process::PROCESS_TABLE.lock();
            table.get(&ppid).cloned()
        };
        if let Some(parent) = parent {
            parent
                .signals
                .lock()
                .raise(crate::syscalls::signal::Signal::SIGCHLD);
            // Arc already resolved: route via the IRQ-safe variant (no table re-lock).
            crate::task::process::route_signal_to_signalfd_for(
                &parent,
                17,
                crate::task::process::SI_CHILD,
                child_pid,
                0,
                0,
            );
        }
    }

    // Mark current thread as exited and schedule away — disable interrupts
    // to prevent a race where an interrupt fires between marking Exited and
    // calling schedule(), causing try_schedule() to switch to idle and the
    // original schedule() to return to userspace.
    unsafe {
        core::arch::asm!("pushfq; pop rax; cli", out("rax") _, options(nostack, preserves_flags));
    }
    crate::task::scheduler::with_current_thread(|thread| {
        thread.status = crate::task::thread::ThreadStatus::Exited;
    });
    crate::task::scheduler::schedule();
    // schedule() should never return; if it does, halt.
    loop {
        x86_64::instructions::interrupts::enable_and_hlt();
    }
}

pub fn sys_set_tid_address(tidptr: *const u32) -> u64 {
    match get_current_process() {
        Some(proc) => {
            *proc.clear_child_tid.lock() = tidptr as u64;
            proc.id
        }
        None => 0,
    }
}

/// Close all file descriptors for a dying process.
/// Called from the scheduler's exit path before freeing the address space.
pub fn process_close_all_fds(proc: &crate::task::process::Process) {
    // Drain the fd table under the lock so no stale entries remain.
    let descs: alloc::vec::Vec<FileDescriptor> = {
        let mut files = proc.files.lock();
        files.fd_table.drain(..).flatten().collect()
    };
    for desc in descs {
        match desc {
            #[cfg(feature = "net")]
            FileDescriptor::Socket(handle, _stype) => {
                super::net_helpers::remove_from_reuseport(proc.id, handle);
                super::net_helpers::tcp_stats_remove(proc.id, handle);
                crate::net::SOCKETS.lock().remove(handle);
            }
            FileDescriptor::UnixSocket(handle, _) => {
                crate::net::unix::cleanup_unix_socket(handle);
            }
            FileDescriptor::SignalFd(handle) => {
                super::SIGNAL_FDS.lock().remove(&handle);
            }
            FileDescriptor::InotifyFd { instance_key, .. } => {
                super::inotify::inotify_close(instance_key);
            }
            FileDescriptor::Mqueue(obj) => {
                // process exit closes every descriptor: same flush behaviour.
                obj.queue().clear_notify(proc.id);
            }
            FileDescriptor::EventFd(data) => {
                crate::task::scheduler::wake_pipe(data.lock().key);
            }
            FileDescriptor::TimerFd(data) => {
                crate::task::scheduler::wake_pipe(data.lock().key);
            }
            FileDescriptor::IoUringFd(data) => {
                let key = data
                    .lock()
                    .downcast_ref::<crate::syscalls::io_uring::IoUringInstance>()
                    .map_or(0, |i| i.key);
                crate::task::scheduler::wake_pipe(key);
            }
            _ => {} // File, PtyMaster, PtySlave — dropped by Arc refcount
        }
    }
    proc.files.lock().fd_flags.clear();
}

pub fn sys_exit_group(status: u64) -> u64 {
    crate::println!("[PROCESS] Thread group exited with {}", status);
    sys_exit(status)
}

pub fn sys_nanosleep(seconds: u64, nanoseconds: u64) -> u64 {
    // 1 tick = 1 timer interrupt. Assuming 100Hz = 10ms per tick.
    let ms = (seconds * 1000) + (nanoseconds / 1_000_000);
    let sleep_ticks = core::cmp::max(1, ms / 10);

    if check_signal_interrupt() {
        return errno::Errno::EINTR as u64;
    }

    let target_tick = crate::interrupts::get_ticks() + sleep_ticks;

    // Mark the current thread Blocked in place Ã¢â‚¬â€ do NOT take it out of
    // `current_thread`. `prepare_switch` saves the block-point context into
    // the thread's own `stack_ptr`, and when woken the thread resumes inside
    // `schedule()` and returns here Ã¢â€ â€™ syscall postamble Ã¢â€ â€™ sysretq.
    {
        let mut sched = crate::task::scheduler::this_cpu_sched().lock();
        if let Some(current) = sched.current_thread.as_mut() {
            current.status = crate::task::thread::ThreadStatus::Blocked;
            current.sleep_until = Some(target_tick);
        }
    }

    crate::task::scheduler::schedule();
    0
}

pub fn sys_sysinfo(buf: *mut u64) -> u64 {
    let uptime_ticks = crate::interrupts::get_ticks();
    let uptime_secs = uptime_ticks / 100;
    let info = [
        0u64,        // total_ram (pages)
        0u64,        // free_ram (pages)
        uptime_secs, // uptime_seconds
        0u64,        // processes
        1u64,        // load_avg_1m (1<<16 fixed point)
    ];
    if unsafe {
        crate::syscalls::user_access::copy_to_user(
            buf as *mut u8,
            core::slice::from_raw_parts(info.as_ptr() as *const u8, info.len() * 8),
        )
    }
    .is_err()
    {
        return errno::Errno::EFAULT as u64;
    }
    0
}

pub fn sys_arch_prctl(code: u64, addr: u64) -> u64 {
    use x86_64::instructions::segmentation::Segment64;
    const ARCH_SET_FS: u64 = 0x1002;
    const ARCH_GET_FS: u64 = 0x1003;

    match code {
        ARCH_SET_FS => {
            unsafe {
                x86_64::registers::segmentation::FS::write_base(x86_64::VirtAddr::new(addr));
            }
            0
        }
        ARCH_GET_FS => {
            let base = x86_64::registers::segmentation::FS::read_base();
            if addr != 0 {
                let val = base.as_u64();
                if unsafe {
                    user_access::copy_to_user(
                        addr as *mut u8,
                        core::slice::from_raw_parts(&val as *const _ as *const u8, 8),
                    )
                }
                .is_err()
                {
                    return errno::Errno::EFAULT as u64;
                }
            }
            0
        }
        _ => errno::Errno::EINVAL as u64,
    }
}

pub fn sys_sched_yield() -> u64 {
    use crate::task::scheduler;
    let switch = {
        let mut sched = scheduler::this_cpu_sched().lock();
        sched.prepare_switch_tls()
    };
    if let Some((old_ptr, new_sp, new_fs, old_fpu, new_fpu)) = switch {
        #[cfg(target_arch = "x86_64")]
        crate::task::thread::switch_thread(old_ptr, new_sp, new_fs, old_fpu, new_fpu);
        #[cfg(target_arch = "aarch64")]
        crate::hal::cpu::switch_thread(old_ptr, new_sp, new_fs);
        // The yielded thread was parked in `switching_old` by
        // prepare_switch; the post-switch drain doesn't run inside a
        // syscall (we return to userland directly), so reclaim it here.
        let mut sched = scheduler::this_cpu_sched().lock();
        scheduler::route_switching_old(&mut sched);
    }
    0
}

pub fn sys_sched_setattr(pid: i64, attr_ptr: *const u8, _flags: u64) -> u64 {
    let proc = if pid == 0 {
        match get_current_process() {
            Some(p) => p,
            None => return errno::Errno::ESRCH as u64,
        }
    } else {
        // ponytail: table lock dropped after clone; Arc holds refcount so this is safe
        let table = crate::task::process::PROCESS_TABLE.lock();
        match table.get(&(pid as u64)) {
            Some(p) => p.clone(),
            None => return errno::Errno::ESRCH as u64,
        }
    };

    if attr_ptr.is_null() {
        return errno::Errno::EFAULT as u64;
    }

    let size = unsafe { *(attr_ptr as *const u32) };
    if size < 8 {
        return errno::Errno::EINVAL as u64;
    }

    let policy = unsafe { *(attr_ptr.add(4) as *const u32) };
    // Validate policy: 0=SCHED_NORMAL, 1=SCHED_FIFO, 2=SCHED_RR, 3=SCHED_BATCH, 6=SCHED_DEADLINE
    if policy > 6 || policy == 4 || policy == 5 {
        return errno::Errno::EINVAL as u64;
    }

    let nice_or_rt_prio = if size >= 12 {
        unsafe { *(attr_ptr.add(8) as *const i32) }
    } else {
        0
    };

    // Read SCHED_DEADLINE attributes if policy is DEADLINE
    let (sched_runtime, sched_deadline, sched_period) = if policy == 6 {
        if size < 48 {
            return errno::Errno::EINVAL as u64;
        }
        let mut runtime: u64 = 0;
        let mut deadline: u64 = 0;
        let mut period: u64 = 0;
        // SAFETY: We create a slice pointing to valid local stack variables (runtime, deadline, period)
        // which are properly aligned and initialized. The slice is only used for copy_from_user.
        let runtime_slice =
            unsafe { core::slice::from_raw_parts_mut(&mut runtime as *mut u64 as *mut u8, 8) };
        let deadline_slice =
            unsafe { core::slice::from_raw_parts_mut(&mut deadline as *mut u64 as *mut u8, 8) };
        let period_slice =
            unsafe { core::slice::from_raw_parts_mut(&mut period as *mut u64 as *mut u8, 8) };
        if unsafe { user_access::copy_from_user(runtime_slice, attr_ptr.add(16)) }.is_err()
            || unsafe { user_access::copy_from_user(deadline_slice, attr_ptr.add(24)) }.is_err()
            || unsafe { user_access::copy_from_user(period_slice, attr_ptr.add(32)) }.is_err()
        {
            return errno::Errno::EFAULT as u64;
        }
        if runtime == 0 || deadline == 0 || period == 0 || deadline > period {
            return errno::Errno::EINVAL as u64;
        }
        (runtime, deadline, period)
    } else {
        (0, 0, 0)
    };

    // Map scheduling policy to priority and RT fields
    let (priority, rt_priority, rr_quantum) = if policy == 1 || policy == 2 {
        // SCHED_FIFO / SCHED_RR: rt_priority 1-99
        let rt_prio = (nice_or_rt_prio as u32).clamp(1, 99);
        let quantum = if policy == 2 { 4u32 } else { 0u32 }; // 4 ticks for RR
                                                             // RT threads go to priority level 7 (highest) for queue ordering
        (7u8, rt_prio, quantum)
    } else if policy == 6 {
        // SCHED_DEADLINE: highest priority for queue ordering
        (7u8, 0, 0)
    } else {
        // SCHED_NORMAL (0) / SCHED_BATCH (3): map nice [-20..19] to priority [0..7]
        let nice = nice_or_rt_prio;
        let p = if nice <= -15 {
            7u8
        } else if nice <= -10 {
            6u8
        } else if nice <= -5 {
            5u8
        } else if nice <= 0 {
            4u8
        } else if nice <= 5 {
            3u8
        } else if nice <= 10 {
            2u8
        } else if nice <= 15 {
            1u8
        } else {
            0u8
        };
        (p, 0u32, 0u32)
    };

    // Update current thread if it belongs to the target process
    let mut sched = crate::task::scheduler::this_cpu_sched().lock();
    if let Some(ref mut cur) = sched.current_thread {
        if let Some(ref p) = cur.process {
            if p.id == proc.id {
                cur.policy = policy;
                cur.rt_priority = rt_priority;
                cur.rr_time_slice = rr_quantum;
                cur.priority = priority;
                cur.sched_class = policy;
                if policy == 6 {
                    cur.sched_runtime = sched_runtime;
                    cur.sched_deadline = sched_deadline;
                    cur.sched_period = sched_period;
                    cur.stride = 0; // DEADLINE threads don't use stride
                } else if policy == 1 || policy == 2 {
                    cur.stride = 0; // RT threads don't use stride
                }
            }
        }
    }
    drop(sched);

    // Update global pending queue threads
    let mut pend = crate::task::scheduler::GLOBAL.pending_queue.lock();
    for t in pend.iter_mut() {
        if let Some(ref p) = t.process {
            if p.id == proc.id {
                t.policy = policy;
                t.rt_priority = rt_priority;
                t.rr_time_slice = rr_quantum;
                t.priority = priority;
                t.sched_class = policy;
                if policy == 6 {
                    t.sched_runtime = sched_runtime;
                    t.sched_deadline = sched_deadline;
                    t.sched_period = sched_period;
                    t.stride = 0;
                } else if policy == 1 || policy == 2 {
                    t.stride = 0;
                }
            }
        }
    }
    drop(pend);
    0
}

pub fn sys_sched_getattr(pid: i64, attr_ptr: *mut u8, size: u64, _flags: u64) -> u64 {
    let target = if pid == 0 {
        match get_current_process() {
            Some(p) => p,
            None => return errno::Errno::ESRCH as u64,
        }
    } else {
        let table = crate::task::process::PROCESS_TABLE.lock();
        match table.get(&(pid as u64)) {
            Some(p) => p.clone(),
            None => return errno::Errno::ESRCH as u64,
        }
    };

    if attr_ptr.is_null() {
        return errno::Errno::EFAULT as u64;
    }
    let out_size = if size == 0 { 12u32 } else { size as u32 };

    // Get current thread priority if it belongs to target process
    let priority = {
        let sched = crate::task::scheduler::this_cpu_sched().lock();
        if let Some(ref cur) = sched.current_thread {
            if let Some(ref p) = cur.process {
                if p.id == target.id {
                    cur.priority
                } else {
                    3u8
                }
            } else {
                3u8
            }
        } else {
            3u8
        }
    };

    let nice = match priority {
        7 => -20,
        6 => -10,
        5 => -5,
        4 => 0,
        3 => 5,
        2 => 10,
        1 => 15,
        _ => 19,
    };

    if unsafe {
        user_access::copy_to_user(
            attr_ptr,
            core::slice::from_raw_parts(&out_size as *const _ as *const u8, 4),
        )
    }
    .is_err()
    {
        return errno::Errno::EFAULT as u64;
    }
    if out_size >= 8 {
        let zero = 0u32;
        if unsafe {
            user_access::copy_to_user(
                attr_ptr.add(4),
                core::slice::from_raw_parts(&zero as *const _ as *const u8, 4),
            )
        }
        .is_err()
        {
            return errno::Errno::EFAULT as u64;
        }
    }
    if out_size >= 12 {
        let nice_le = nice as u32;
        if unsafe {
            user_access::copy_to_user(
                attr_ptr.add(8),
                core::slice::from_raw_parts(&nice_le as *const _ as *const u8, 4),
            )
        }
        .is_err()
        {
            return errno::Errno::EFAULT as u64;
        }
    }
    0
}

/// sched_setaffinity(pid, cpusetsize, mask)
/// Sets the CPU affinity mask for a thread/process.
pub fn sys_sched_setaffinity(pid: i64, cpusetsize: u64, mask_ptr: u64) -> u64 {
    let target = if pid == 0 {
        match get_current_process() {
            Some(p) => p,
            None => return errno::Errno::ESRCH as u64,
        }
    } else {
        let table = crate::task::process::PROCESS_TABLE.lock();
        match table.get(&(pid as u64)) {
            Some(p) => p.clone(),
            None => return errno::Errno::ESRCH as u64,
        }
    };

    // cpusetsize must be at least 8 bytes (64-bit mask)
    if cpusetsize < 8 {
        return errno::Errno::EINVAL as u64;
    }
    if mask_ptr == 0 {
        return errno::Errno::EFAULT as u64;
    }

    let mut mask: u64 = 0;
    let mask_slice =
        unsafe { core::slice::from_raw_parts_mut(&mut mask as *mut u64 as *mut u8, 8) };
    if unsafe { user_access::copy_from_user(mask_slice, mask_ptr as *const u8) }.is_err() {
        return errno::Errno::EFAULT as u64;
    }

    // Mask must have at least one bit set
    if mask == 0 {
        return errno::Errno::EINVAL as u64;
    }

    // Limit to MAX_CPUS
    let max_mask = (1u64 << crate::task::scheduler::MAX_CPUS) - 1;
    mask &= max_mask;
    if mask == 0 {
        return errno::Errno::EINVAL as u64;
    }

    // Update current thread if it belongs to this process
    {
        let mut sched = crate::task::scheduler::this_cpu_sched().lock();
        if let Some(ref mut cur) = sched.current_thread {
            if let Some(ref p) = cur.process {
                if p.id == target.id {
                    cur.affinity_mask = mask;
                }
            }
        }
    }

    // Update all threads in pending queue
    {
        let mut pend = crate::task::scheduler::GLOBAL.pending_queue.lock();
        for t in pend.iter_mut() {
            if let Some(ref p) = t.process {
                if p.id == target.id {
                    t.affinity_mask = mask;
                }
            }
        }
    }

    0
}

/// sched_getaffinity(pid, cpusetsize, mask)
/// Gets the CPU affinity mask for a thread/process.
pub fn sys_sched_getaffinity(pid: i64, cpusetsize: u64, mask_ptr: u64) -> u64 {
    if cpusetsize < 8 {
        return errno::Errno::EINVAL as u64;
    }
    if mask_ptr == 0 {
        return errno::Errno::EFAULT as u64;
    }

    let target = if pid == 0 {
        match get_current_process() {
            Some(p) => p,
            None => return errno::Errno::ESRCH as u64,
        }
    } else {
        let table = crate::task::process::PROCESS_TABLE.lock();
        match table.get(&(pid as u64)) {
            Some(p) => p.clone(),
            None => return errno::Errno::ESRCH as u64,
        }
    };

    // Try to get from current thread first
    let mask = {
        let sched = crate::task::scheduler::this_cpu_sched().lock();
        if let Some(ref cur) = sched.current_thread {
            if let Some(ref p) = cur.process {
                if p.id == target.id {
                    cur.affinity_mask
                } else {
                    0xFFFFFFFFFFFFFFFF
                }
            } else {
                0xFFFFFFFFFFFFFFFF
            }
        } else {
            0xFFFFFFFFFFFFFFFF
        }
    };

    let max_mask = (1u64 << crate::task::scheduler::MAX_CPUS) - 1;
    let final_mask = mask & max_mask;

    if unsafe {
        user_access::copy_to_user(
            mask_ptr as *mut u8,
            core::slice::from_raw_parts(&final_mask as *const u64 as *const u8, 8),
        )
    }
    .is_err()
    {
        return errno::Errno::EFAULT as u64;
    }

    0
}

pub fn sys_fork(regs_ptr: *mut u64) -> u64 {
    use crate::memory::buddy::BuddyFrameAllocator;
    use crate::task::process::Process;

    // The parent is THIS CPU's current thread's process — never the global
    // CURRENT_PROCESS mirror, which another CPU's context switch can
    // overwrite between syscall entry and here (fork would clone the wrong
    // process as the parent and corrupt the child's ancestry — the child
    // inherits the wrong fd table, address space, and parentage).
    let parent_arc = {
        let sched = crate::task::scheduler::this_cpu_sched().lock();
        sched
            .current_thread
            .as_ref()
            .and_then(|t| t.process.clone())
    };
    let Some(parent) = parent_arc else {
        return errno::Errno::EPERM as u64;
    };
    // Cgroup pids.max check
    {
        let cg_path = &parent.cgroup_path;
        let hierarchy = crate::syscalls::cgroup::cgroup_ensure();
        if let Some(cg) = hierarchy.find_cgroup(cg_path) {
            if !cg.can_fork() {
                return errno::Errno::EAGAIN as u64;
            }
        }
    }
    let parent_id = parent.id;
    // 1. Clone Address Space with CoW
    let mut frame_allocator = BuddyFrameAllocator;
    let child_as = match parent.address_space.clone_cow(&mut frame_allocator) {
        Some(as_space) => as_space,
        None => return errno::Errno::ENOMEM as u64,
    };

    // 2. Create new Process
    let child_pid = Process::next_id();
    let mut child_process = Process::new(child_pid, Some(parent_id), child_as);
    {
        let parent_vmas = parent.memory.lock().vmas.clone();
        child_process.memory.lock().vmas = parent_vmas;
    }
    // Clone isolate for CoW virtual memory tracking
    if let Some(ref parent_isolate) = parent.isolate {
        child_process.isolate =
            parent_isolate.clone_cow(child_pid, &mut crate::memory::buddy::BuddyFrameAllocator);
    }
    child_process.entry_point = parent.entry_point;
    child_process.files.lock().fd_table = parent.files.lock().fd_table.clone();
    child_process.files.lock().fd_flags = parent.files.lock().fd_flags.clone();
    child_process.files.lock().dir_fds = parent.files.lock().dir_fds.clone();
    child_process.clone_credentials_from(&parent);
    {
        let p_id = parent.identity.lock();
        let mut c_id = child_process.identity.lock();
        c_id.pgid = p_id.pgid;
        c_id.session = p_id.session;
        c_id.is_group_leader = false;
    }
    // Copy the brk pointer: the child heap region must mirror the parent
    // or demand-paging of inherited brk pages SIGSEGVs.
    child_process.memory.lock().brk = parent.memory.lock().brk;
    let child_arc = Arc::new(child_process);

    // 3. Clone current thread (deep copy stack) BEFORE registering the
    // child, so a stack-alloc failure leaves no orphan in children/table.
    let child_thread = {
        let sched = crate::task::scheduler::this_cpu_sched().lock();
        match sched.current_thread.as_ref() {
            Some(t) => match t.clone_fork(child_arc.clone(), regs_ptr) {
                Some(t) => t,
                None => return errno::Errno::ENOMEM as u64,
            },
            None => {
                crate::serial_write("[FORK] no current thread!\n");
                return errno::Errno::EPERM as u64;
            }
        }
    };

    // Track child in parent and global table
    parent.children.lock().push(child_pid);
    crate::task::process::Process::register(child_arc.clone());

    // Update vDSO with current process info (cgroup, namespace, capabilities)
    #[cfg(target_arch = "x86_64")]
    crate::vdso_update_process_info(
        crate::smp::get_cpu_id() as u32,
        Some(parent.cgroup_path.len() as u64),
        0, // namespace flags - TODO: implement
        parent.creds.lock().cap_effective,
    );

    // 4. Add to scheduler
    crate::task::scheduler::spawn_thread(child_thread);

    child_pid
}

/// Release the page tables and frame references taken by the COW clone when
/// clone fails before the child is registered anywhere.
fn discard_cloned_child(child: &crate::task::process::Process) {
    if let Some(ref isolate) = child.isolate {
        isolate.destroy();
    }
    child.address_space.destroy();
}

/// Write a `u32` into a not-yet-running child's address space.
///
/// `CLONE_CHILD_SETTID` targets the child's memory. After `clone_cow` that
/// memory is only reachable through the child's page tables — the active CR3
/// is still the parent's — and every writable leaf is COW-marked, so a plain
/// `copy_to_user` would write the parent's private copy and the child would
/// never observe its tid. Resolve through the child's PML4 and break COW on
/// the child side before writing.
fn write_child_u32(
    address_space: &crate::memory::paging::AddressSpace,
    addr: u64,
    value: u32,
) -> Result<(), ()> {
    use x86_64::structures::paging::mapper::TranslateResult;
    use x86_64::structures::paging::{Page, PageTableFlags, Translate};

    if !user_access::validate_ptr(addr as *const u8, core::mem::size_of::<u32>()) {
        return Err(());
    }

    let bytes = value.to_ne_bytes();
    let mut done = 0usize;
    while done < bytes.len() {
        let va = x86_64::VirtAddr::new(addr + done as u64);
        // SAFETY: the child has not been spawned yet, so this PML4 is
        // exclusively owned here and no other CPU can walk or mutate it. The
        // mapper resolves the child's tables through the HHDM; it never
        // switches CR3, so the parent keeps running on its own address space.
        let mapper = unsafe { address_space.mapper() }.ok_or(())?;
        let (mut phys, mut flags, frame_size) = match mapper.translate(va) {
            TranslateResult::Mapped {
                frame,
                offset,
                flags,
            } => (frame.start_address().as_u64() + offset, flags, frame.size()),
            _ => return Err(()),
        };
        if !flags.contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE) {
            return Err(());
        }
        if frame_size == 4096 && (flags.bits() & (1 << 9)) != 0 {
            // SAFETY: `va` is inside a mapped 4 KiB user leaf of this address
            // space; handle_cow duplicates the shared frame into this
            // space's own tables before the write below.
            if unsafe { address_space.handle_cow(Page::containing_address(va)) } != Some(true) {
                return Err(());
            }
            let remapped = match mapper.translate(va) {
                TranslateResult::Mapped {
                    frame,
                    offset,
                    flags,
                    ..
                } => (frame.start_address().as_u64() + offset, flags),
                _ => return Err(()),
            };
            phys = remapped.0;
            flags = remapped.1;
        }
        if !flags.contains(PageTableFlags::WRITABLE) {
            return Err(());
        }

        let chunk = core::cmp::min(4096 - (va.as_u64() & 0xFFF) as usize, bytes.len() - done);
        // SAFETY: `phys` translates a present writable user leaf of the
        // child's tables and the physical-memory offset maps RAM; `chunk`
        // stays inside that 4 KiB page, and `bytes` has enough bytes left.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr().add(done),
                (crate::memory::physical_memory_offset() + phys) as *mut u8,
                chunk,
            );
        }
        done += chunk;
    }
    Ok(())
}

pub fn sys_clone(
    flags: u64,
    child_stack: u64,
    parent_tid: *mut u32,
    child_tidptr: *mut u32,
    child_tls: u64,
    regs_ptr: *mut u64,
) -> u64 {
    use crate::memory::buddy::BuddyFrameAllocator;
    use crate::task::process::Process;

    const CLONE_SETTLS: u64 = 0x80000;
    const CLONE_PARENT_SETTID: u64 = 0x00100000;
    const CLONE_CHILD_SETTID: u64 = 0x02000000;
    const CLONE_CHILD_CLEARTID: u64 = 0x00200000;

    // Same as sys_fork: derive the parent from THIS CPU's current thread, not
    // the global CURRENT_PROCESS mirror (another CPU's switch can overwrite it
    // between syscall entry and here, cloning the wrong process).
    let parent_arc = {
        let sched = crate::task::scheduler::this_cpu_sched().lock();
        sched
            .current_thread
            .as_ref()
            .and_then(|t| t.process.clone())
    };
    let Some(parent) = parent_arc else {
        return errno::Errno::EPERM as u64;
    };
    let child_pid = Process::next_id();

    let child_as = match parent.address_space.clone_cow(&mut BuddyFrameAllocator) {
        Some(as_space) => as_space,
        None => return errno::Errno::ENOMEM as u64,
    };

    let mut child_process = Process::new(child_pid, Some(parent.id), child_as);
    {
        let parent_vmas = parent.memory.lock().vmas.clone();
        child_process.memory.lock().vmas = parent_vmas;
    }
    // Clone isolate for CoW virtual memory tracking
    if let Some(ref parent_isolate) = parent.isolate {
        child_process.isolate = parent_isolate.clone_cow(child_pid, &mut BuddyFrameAllocator);
    }
    child_process.entry_point = parent.entry_point;
    child_process.files.lock().fd_table = parent.files.lock().fd_table.clone();
    child_process.files.lock().fd_flags = parent.files.lock().fd_flags.clone();
    child_process.files.lock().dir_fds = parent.files.lock().dir_fds.clone();
    *child_process.signal_handlers.lock() = *parent.signal_handlers.lock();
    child_process.clone_credentials_from(&parent);
    {
        let p_id = parent.identity.lock();
        let mut c_id = child_process.identity.lock();
        c_id.pgid = p_id.pgid;
        c_id.session = p_id.session;
        c_id.is_group_leader = false;
    }

    if flags & CLONE_CHILD_CLEARTID != 0 && !child_tidptr.is_null() {
        *child_process.clear_child_tid.lock() = child_tidptr as u64;
    }

    if flags & CLONE_CHILD_SETTID != 0
        && !child_tidptr.is_null()
        && write_child_u32(
            &child_process.address_space,
            child_tidptr as u64,
            child_pid as u32,
        )
        .is_err()
    {
        discard_cloned_child(&child_process);
        return errno::Errno::EFAULT as u64;
    }

    if flags & CLONE_PARENT_SETTID != 0 && !parent_tid.is_null() {
        let val = child_pid as u32;
        if unsafe {
            user_access::copy_to_user(
                parent_tid as *mut u8,
                core::slice::from_raw_parts(&val as *const u32 as *const u8, 4),
            )
        }
        .is_err()
        {
            discard_cloned_child(&child_process);
            return errno::Errno::EFAULT as u64;
        }
    }

    let child_arc = Arc::new(child_process);

    // Clone thread before registering Ã¢â‚¬â€ a stack-alloc failure must not
    // leave an orphan child in PROCESS_TABLE/children.
    let child_thread = {
        let sched = crate::task::scheduler::this_cpu_sched().lock();
        match sched.current_thread.as_ref() {
            Some(t) => match t.clone_thread(child_arc.clone(), regs_ptr, child_stack) {
                Some(t) => t,
                None => {
                    discard_cloned_child(&child_arc);
                    return errno::Errno::ENOMEM as u64;
                }
            },
            None => {
                discard_cloned_child(&child_arc);
                return errno::Errno::EPERM as u64;
            }
        }
    };

    parent.children.lock().push(child_pid);
    crate::task::process::Process::register(child_arc.clone());

    let mut child_thread = child_thread;
    if flags & CLONE_SETTLS != 0 {
        child_thread.fs_base = child_tls;
    }

    crate::task::scheduler::spawn_thread(child_thread);
    child_pid
}

pub fn sys_wait4(pid: i64, status_ptr: *mut i32, options: i32, _rusage: *mut u8) -> u64 {
    const WNOHANG: i32 = 1;
    const WUNTRACED: i32 = 2;
    let parent_id = match get_current_process() {
        Some(p) => p.id,
        None => return errno::Errno::ESRCH as u64,
    };

    let mut child_to_reap = None;
    loop {
        // Find an exited child
        {
            let process_table = crate::task::process::PROCESS_TABLE.lock();
            let parent = match process_table.get(&parent_id) {
                Some(p) => p,
                None => {
                    return 0;
                }
            };
            let children_pids = parent.children.lock();

            for &child_pid in children_pids.iter() {
                if pid != -1 && child_pid != pid as u64 {
                    continue;
                }

                if let Some(child) = process_table.get(&child_pid) {
                    let status = child.exit_code.load(core::sync::atomic::Ordering::Relaxed);
                    if status != i32::MIN {
                        child_to_reap = Some((child_pid, status));
                        break;
                    }
                }
            }
        }

        if let Some((child_pid, status)) = child_to_reap.take() {
            if !status_ptr.is_null() {
                let bytes = status.to_ne_bytes();
                // SAFETY: status_ptr is non-null; copy_to_user validates the
                // userspace range and reports a fault instead of writing a
                // kernel address.
                if unsafe { user_access::copy_to_user(status_ptr as *mut u8, &bytes) }.is_err() {
                    return errno::Errno::EFAULT as u64;
                }
            }

            // The snapshot above dropped the table lock for the user copy, so
            // the index it saw may describe a different child now. Re-resolve
            // by pid and treat a vanished parent/child as a lost race.
            {
                let mut process_table = crate::task::process::PROCESS_TABLE.lock();
                let parent = match process_table.get(&parent_id) {
                    Some(p) => p.clone(),
                    None => return errno::Errno::ECHILD as u64,
                };
                let mut children = parent.children.lock();
                match children.iter().position(|&p| p == child_pid) {
                    Some(index) => {
                        children.remove(index);
                    }
                    None => return errno::Errno::ECHILD as u64,
                }
                drop(children);
                process_table.remove(&child_pid);
            }
            return child_pid;
        }

        // No child exited yet Ã¢â‚¬â€ check for signals before sleeping
        if check_signal_interrupt() {
            return errno::Errno::EINTR as u64;
        }

        // WNOHANG: report nothing to reap instead of blocking.
        if options & WNOHANG != 0 {
            return 0;
        }

        // Block the current thread for one tick instead of spinning; the
        // timer tick re-wakes it and the loop re-scans the child table.
        {
            let mut sched = crate::task::scheduler::this_cpu_sched().lock();
            if let Some(current) = sched.current_thread.as_mut() {
                current.status = crate::task::thread::ThreadStatus::Blocked;
                current.sleep_until = Some(crate::interrupts::get_ticks() + 1);
            }
        }
        crate::task::scheduler::schedule();
    }
}

pub fn sys_getpid() -> u64 {
    // Fast path: read from per-CPU cached PID (lock-free, updated at context switch)
    #[cfg(target_arch = "x86_64")]
    {
        let cpu_idx = crate::smp::get_cpu_id();
        let pid = CURRENT_PID[cpu_idx].load(Ordering::Acquire);
        if pid != 0 {
            return pid;
        }
    }
    // Fallback: vDSO seqlock path with CPU migration validation
    #[cfg(target_arch = "x86_64")]
    {
        let expected_cpu = crate::smp::get_cpu_id();
        let vdso_ptr = crate::vdso_page();
        if !vdso_ptr.is_null() {
            // SAFETY: vdso_page returns valid pointer if not null
            let vdso = unsafe { &*vdso_ptr };
            let mut seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
            loop {
                let pid = vdso.pid.load(Ordering::Relaxed);
                let seq2 = vdso.pid_cpu_seq.load(Ordering::Acquire);
                // Validate CPU migration: check that the vDSO page's cpu_id matches expected
                let vdso_cpu = vdso.cpu_id.load(Ordering::Relaxed);
                if seq == seq2 && seq % 2 == 0 && vdso_cpu == expected_cpu as u32 {
                    return pid;
                }
                seq = seq2;
            }
        }
    }
    // Fallback: slow path
    get_current_process().map_or(0, |p| p.id)
}

pub fn sys_getcpu(cpu: *mut u32, node: *mut u32) -> u64 {
    use crate::syscalls::user_access;
    let cpu_id = {
        #[cfg(target_arch = "x86_64")]
        {
            crate::smp::get_cpu_id() as u32
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            0u32
        }
    };

    // Fast path: read from per-CPU cached CPU ID (lock-free, updated at context switch)
    let cpu_val = {
        #[cfg(target_arch = "x86_64")]
        {
            let cpu_idx = crate::smp::get_cpu_id();
            let cached_cpu = CURRENT_CPU_ID[cpu_idx].load(Ordering::Acquire);
            if cached_cpu != 0 {
                cached_cpu
            } else {
                // Fallback: vDSO seqlock path with CPU migration validation
                let vdso_ptr = crate::vdso_page();
                if !vdso_ptr.is_null() {
                    // SAFETY: vdso_page returns valid pointer if not null
                    let vdso = unsafe { &*vdso_ptr };
                    let mut seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
                    loop {
                        let cpu = vdso.cpu_id.load(Ordering::Relaxed);
                        let seq2 = vdso.pid_cpu_seq.load(Ordering::Acquire);
                        // Validate CPU migration: check that the vDSO page's cpu_id matches expected
                        if seq == seq2 && seq % 2 == 0 && cpu == crate::smp::get_cpu_id() as u32 {
                            break cpu;
                        }
                        seq = seq2;
                    }
                } else {
                    cpu_id
                }
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            cpu_id
        }
    };

    // Write CPU to user pointer (Linux getcpu behavior)
    if !cpu.is_null()
        && unsafe { user_access::copy_to_user(cpu as *mut u8, &cpu_val.to_ne_bytes()) }.is_err()
    {
        return errno::Errno::EFAULT as u64;
    }

    // Node is optional; write 0 if provided (we don't track NUMA nodes)
    if !node.is_null() {
        let node_val: u32 = 0;
        if unsafe { user_access::copy_to_user(node as *mut u8, &node_val.to_ne_bytes()) }.is_err() {
            return errno::Errno::EFAULT as u64;
        }
    }

    0
}

pub fn sys_execve(
    path_ptr: *const u8,
    argv_ptr: *const *const u8,
    envp_ptr: *const *const u8,
    _regs_ptr: *mut u64,
) -> u64 {
    use crate::syscalls::user_access;

    // 1. Copy path, argv, and envp from user space
    let path = match unsafe { user_access::read_user_string(path_ptr, crate::vfs::PATH_MAX) } {
        Ok(s) => s,
        Err(_) => return errno::Errno::EFAULT as u64,
    };

    // LSM hook: exec permission check
    let subj = crate::security::current_subject();
    if !crate::security::hook_file_perm(&subj, &path, "exec") {
        return errno::Errno::EACCES as u64;
    }

    // Read argv
    let mut argv = Vec::new();
    if !argv_ptr.is_null() {
        let mut i = 0;
        loop {
            let mut ptr: *const u8 = core::ptr::null();
            unsafe {
                if user_access::copy_from_user(
                    core::slice::from_raw_parts_mut(&mut ptr as *mut _ as *mut u8, 8),
                    argv_ptr.add(i) as *const u8,
                )
                .is_err()
                {
                    break;
                }
            }
            if ptr.is_null() {
                break;
            }
            if let Ok(s) = unsafe { user_access::read_user_string(ptr, 256) } {
                argv.push(s);
            } else {
                break;
            }
            i += 1;
            if i > 64 {
                break;
            }
        }
    }

    // Read envp (same pattern as argv)
    let mut envp = Vec::new();
    if !envp_ptr.is_null() {
        let mut i = 0;
        loop {
            let mut ptr: *const u8 = core::ptr::null();
            unsafe {
                if user_access::copy_from_user(
                    core::slice::from_raw_parts_mut(&mut ptr as *mut _ as *mut u8, 8),
                    envp_ptr.add(i) as *const u8,
                )
                .is_err()
                {
                    break;
                }
            }
            if ptr.is_null() {
                break;
            }
            if let Ok(s) = unsafe { user_access::read_user_string(ptr, 1024) } {
                envp.push(s);
            } else {
                break;
            }
            i += 1;
            if i > 256 {
                break;
            }
        }
    }

    // 2. Resolve path and check permissions
    let node = match crate::vfs::VFS.lock().resolve_path(&path) {
        Some(n) => n,
        None => return errno::Errno::ENOENT as u64,
    };

    // Require execute permission on the binary
    if !check_node_permission(&node, 1) {
        return errno::Errno::EACCES as u64;
    }

    // Setuid/setgid enforcement
    if let Ok(stat) = node.stat() {
        let mode = stat.st_mode;
        let is_setuid = (mode & 0o4000) != 0;
        let is_setgid = (mode & 0o2000) != 0;
        if is_setuid || is_setgid {
            // LSM: allow setuid execution?
            let subj = crate::security::current_subject();
            if !crate::security::hook_setuid_exec(&subj, &path) {
                return errno::Errno::EACCES as u64;
            }
            if let Some(ref proc) = get_current_process() {
                let mut c = proc.credentials();
                if is_setuid {
                    c.euid = stat.st_uid;
                    c.suid = stat.st_uid;
                }
                if is_setgid {
                    c.egid = stat.st_gid;
                    c.sgid = stat.st_gid;
                }
                proc.set_credentials(&c);
            }
        }
    }

    let elf_data = match node.read(usize::MAX) {
        Ok(d) => d,
        Err(_) => return errno::Errno::EIO as u64,
    };

    // 3. Copy fd table and flags from old process. The old process is THIS
    // CPU's current thread's process (per-CPU — the global CURRENT_PROCESS
    // mirror is rewritten by every switch on every CPU and can name a
    // sibling under SMP). Serialize the exec tail across CPUs: concurrent
    // execs otherwise interleave the tail, so one exec'd process can run
    // with another's process context (wrong fd table -> wrong fds after
    // exec). Deriving per-CPU removes the wrong-context source entirely.
    static EXEC_LOCK: crate::sync::IrqSafeMutex<()> = crate::sync::IrqSafeMutex::new(());
    let exec_guard = EXEC_LOCK.lock();
    let (old_fd_table, old_fd_flags) = get_current_process()
        .map(|p| {
            // One acquisition: a second p.files.lock() while the first guard is
            // still alive (Rust temporaries live to the end of the let) would
            // self-deadlock on the non-reentrant IrqSafeMutex.
            let files = p.files.lock();
            (files.fd_table.clone(), files.fd_flags.clone())
        })
        .unwrap_or_default();

    // 4. Load ELF into new AddressSpace
    use crate::memory::paging::AddressSpace;
    use crate::vdso::vdso_map_into;
    let mut frame_allocator = crate::memory::buddy::BuddyFrameAllocator;
    let new_as =
        AddressSpace::new(&mut frame_allocator).expect("Failed to create new AddressSpace");

    // Map vDSO page into the new address space
    if let Some(mut mapper) = unsafe { new_as.mapper() } {
        if let Err(()) = vdso_map_into(&mut mapper, &mut frame_allocator) {
            crate::serial_write("[EXEC] vDSO mapping failed\n");
        }
    }

    let process = match crate::task::process::Process::load_elf(&elf_data, new_as) {
        Ok(p) => p,
        Err(e) => {
            let magic = elf_data
                .get(0..4)
                .map(|b| alloc::format!("{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3]))
                .unwrap_or_else(|| "none".into());
            crate::serial_write(&alloc::format!(
                "[EXEC] load_elf failed path={} bytes={} magic={} err={}\n",
                path,
                elf_data.len(),
                magic,
                e
            ));
            return errno::Errno::ENOEXEC as u64;
        }
    };

    // Detect emulation mode based on ELF header
    crate::emulation::set_emulation(&process, &elf_data);
    if *process.emulation.lock() == crate::task::process::EmulationMode::Linux {
        crate::println!("[EMULATION] Running Linux binary: {}", path);
    }

    // Restore fd table and flags, honoring FD_CLOEXEC (internal bit 0x80000,
    // set by F_SETFD / O_CLOEXEC / MFD_CLOEXEC / SFD_CLOEXEC): those fds are
    // closed across exec.
    let mut new_fd_table = old_fd_table;
    for (i, fl) in old_fd_flags.iter().enumerate() {
        if fl & 0x80000 != 0 {
            if let Some(slot) = new_fd_table.get_mut(i) {
                *slot = None;
            }
        }
    }
    process.files.lock().fd_table = new_fd_table;
    process.files.lock().fd_flags = old_fd_flags;

    let entry = process.entry_point;
    let process_arc = Arc::new(process);

    // Activate new address space BEFORE setting up user stack
    // so virt_to_phys can find the freshly-mapped pages.
    unsafe {
        process_arc.address_space.activate();
    }

    // 4. Setup user stack with argc/argv/envp/auxv
    let user_rsp = match process_arc.setup_user_stack(&argv, &envp, entry, &elf_data) {
        Ok(rsp) => rsp,
        Err(()) => {
            crate::serial_write("[EXEC] OOM: failed to allocate user stack\n");
            return errno::Errno::ENOMEM as u64;
        }
    };

    // 5. Update CURRENT_PROCESS
    {
        let mut cur = crate::task::process::CURRENT_PROCESS.lock();
        *cur = Some(process_arc.clone());
    }

    // Update current thread's process
    {
        crate::task::scheduler::with_current_thread(|thread| {
            thread.process = Some(process_arc.clone());
        });
    }

    drop(exec_guard);

    // Refresh PID publication during exec before entering userspace:
    // update both CURRENT_PID and the vDSO PID to reflect the replacement process
    #[cfg(target_arch = "x86_64")]
    {
        let cpu_idx = crate::smp::get_cpu_id();
        crate::syscalls::process_lifecycle::CURRENT_PID[cpu_idx]
            .store(process_arc.id, Ordering::Release);
    }

    // Update vDSO with new process info (cgroup, namespace, capabilities)
    #[cfg(target_arch = "x86_64")]
    crate::vdso_update_process_info(
        crate::smp::get_cpu_id() as u32,
        Some(process_arc.cgroup_path.len() as u64),
        0, // namespace flags - TODO: implement
        process_arc.creds.lock().cap_effective,
    );

    // Also update vDSO PID/CPU for the current CPU
    #[cfg(target_arch = "x86_64")]
    crate::vdso_update_pid_cpu(process_arc.id, crate::smp::get_cpu_id() as u32);

    unsafe {
        crate::task::thread::jump_to_usermode(entry, user_rsp, None);
    }
}

pub fn sys_getitimer(which: u64, curr_ptr: *mut u8) -> u64 {
    if which != 0 {
        return errno::Errno::EINVAL as u64;
    } // Only ITIMER_REAL
    if curr_ptr.is_null() {
        return errno::Errno::EFAULT as u64;
    }

    let process = match get_current_process() {
        Some(p) => p,
        None => return errno::Errno::ESRCH as u64,
    };
    let it = process.itimer_real.lock();
    let slice = unsafe {
        core::slice::from_raw_parts(
            &*it as *const itimerval as *const u8,
            core::mem::size_of::<itimerval>(),
        )
    };
    if unsafe { user_access::copy_to_user(curr_ptr, slice) }.is_err() {
        return errno::Errno::EFAULT as u64;
    }
    0
}

pub fn sys_setitimer(which: u64, new_ptr: *const u8, old_ptr: *mut u8) -> u64 {
    if which != 0 {
        return errno::Errno::EINVAL as u64;
    } // Only ITIMER_REAL
    let process = match get_current_process() {
        Some(p) => p,
        None => return errno::Errno::ESRCH as u64,
    };

    if !old_ptr.is_null() {
        let it = process.itimer_real.lock();
        let slice = unsafe {
            core::slice::from_raw_parts(
                &*it as *const itimerval as *const u8,
                core::mem::size_of::<itimerval>(),
            )
        };
        if unsafe { user_access::copy_to_user(old_ptr, slice) }.is_err() {
            return errno::Errno::EFAULT as u64;
        }
    }

    if !new_ptr.is_null() {
        let mut new_it: itimerval = itimerval {
            it_interval: timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            it_value: timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
        };
        let slice = unsafe {
            core::slice::from_raw_parts_mut(
                &mut new_it as *mut itimerval as *mut u8,
                core::mem::size_of::<itimerval>(),
            )
        };
        if unsafe { user_access::copy_from_user(slice, new_ptr) }.is_err() {
            return errno::Errno::EFAULT as u64;
        }
        if new_it.it_value.tv_sec < 0 || new_it.it_value.tv_usec < 0 {
            return errno::Errno::EINVAL as u64;
        }
        *process.itimer_real.lock() = new_it;
    }
    0
}

pub fn sys_times(buf_ptr: *mut u8) -> u64 {
    let process = match get_current_process() {
        Some(p) => p,
        None => return 0u64.wrapping_sub(crate::interrupts::get_ticks()),
    };
    let t = tms {
        tms_utime: process.utime.load(core::sync::atomic::Ordering::Relaxed) as i64,
        tms_stime: process.stime.load(core::sync::atomic::Ordering::Relaxed) as i64,
        tms_cutime: process.cutime.load(core::sync::atomic::Ordering::Relaxed) as i64,
        tms_cstime: process.cstime.load(core::sync::atomic::Ordering::Relaxed) as i64,
    };
    if !buf_ptr.is_null() {
        let slice = unsafe {
            core::slice::from_raw_parts(&t as *const tms as *const u8, core::mem::size_of::<tms>())
        };
        if unsafe { user_access::copy_to_user(buf_ptr, slice) }.is_err() {
            return errno::Errno::EFAULT as u64;
        }
    }
    // Return clock ticks since boot
    crate::interrupts::get_ticks()
}

#[cfg(feature = "hypervisor")]
pub fn sys_vm_pause(guest_id: u64) -> u64 {
    let mut hv_lock = crate::hypervisor::HYPERVISOR.lock();
    let hv = match hv_lock.as_mut() {
        Some(hv) => hv,
        None => return errno::Errno::ENODEV as u64,
    };
    match hv.guests.get_mut(&guest_id) {
        Some(guest) => {
            guest.state = crate::hypervisor::VmState::Paused;
            0
        }
        None => errno::Errno::ENOENT as u64,
    }
}

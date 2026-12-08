//! # User Access Helpers
//!
//! Provides safe ways to access userspace memory from the kernel.
//! These functions handle SMAP (Supervisor Mode Access Prevention) by
//! using `stac` and `clac` instructions where appropriate.

use core::sync::atomic::{AtomicBool, Ordering};

/// Error type for user string reading, distinguishing fault from "no NUL".
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum UserStringError {
    /// Invalid pointer or page fault.
    Fault,
    /// No null terminator within max_len.
    NoNul,
    /// Invalid UTF-8 sequence.
    InvalidUtf8,
}

/// Whether the CPU supports SMAP. Initialized once at boot via CPUID.
static HAS_SMAP: AtomicBool = AtomicBool::new(false);

// x86-64 copy with exception-style fixup. `rep movsb` faults if the user
// range contains an unmapped page; the page-fault handler redirects RIP to
// `user_copy_fault_return`, which returns 1 (failure). Otherwise 0.
core::arch::global_asm!(
    r#"
    .global user_copy_bytes
    user_copy_bytes:
        mov rax, rdx
        mov rcx, rdx
        rep movsb
        xor eax, eax
        ret
    .global user_copy_fault_return
    user_copy_fault_return:
        mov eax, 1
        ret
    "#
);
extern "C" {
    fn user_copy_bytes(dst: *mut u8, src: *const u8, len: usize) -> usize;
}
// Address of the asm fixup label — the page-fault handler iret's here to
// abort an active copy.
extern "C" {
    static user_copy_fault_return: u8;
}

/// True while the kernel is copying from/to user memory on the current CPU.
/// The page-fault handler checks this: a fault while true means "bad user
/// pointer" → abort the copy instead of panicking the kernel.
pub fn user_copy_active() -> bool {
    crate::syscalls::get_per_cpu()
        .user_copy_nest
        .load(Ordering::Relaxed)
        > 0
}

/// Address the page-fault handler must return to to abort the active copy.
pub fn user_copy_fixup_addr() -> u64 {
    core::ptr::addr_of!(user_copy_fault_return) as u64
}

/// Abort the in-flight `user_copy_bytes` and return "failed" to its caller,
/// without ever returning here. Called by the page-fault handler when a
/// user-range fault inside a copy cannot be resolved (COW/swap/demand).
///
/// The trampoline stored the CPU entry RSP (pointing at the error code) in
/// `PerCpuData::pf_entry_rsp` and the interrupted callee-saved registers in
/// `PerCpuData::pf_callee_saved`. The x86-interrupt handler clobbered those
/// registers while deciding to abort, and we iretq out of the handler
/// directly — bypassing its ABI epilogue — so we restore them here first.
/// Then we overwrite the saved RIP slot with the fixup and iretq into it;
/// the fixup (`mov eax, 1; ret`) returns to the copy routine's caller where
/// the nest count is decremented and `clac` runs.
pub fn abort_user_copy() -> ! {
    let fixup = user_copy_fixup_addr();
    unsafe {
        core::arch::asm!(
            // Restore callee-saved regs stashed by the vahi_pf_dispatch
            // trampoline (offsets match PerCpuData::pf_callee_saved). The
            // interrupted context was inside `user_copy_bytes`, which per the
            // C ABI may clobber caller-saved regs but must preserve these;
            // the x86-interrupt handler clobbered them while running and we
            // iretq out directly, bypassing its ABI epilogue.
            "mov rax, gs:[0x0]",
            "mov rbx, [rax + 0x50]",
            "mov rbp, [rax + 0x58]",
            "mov r12, [rax + 0x60]",
            "mov r13, [rax + 0x68]",
            "mov r14, [rax + 0x70]",
            "mov r15, [rax + 0x78]",
            // rax = entry RSP (points at error code), overwrite saved RIP slot.
            "mov rax, [rax + 0x48]",
            "mov qword ptr [rax + 8], rsi",
            "mov rsp, rax",
            "add rsp, 8",
            "iretq",
            // fixup rides in rsi (caller-saved, not restored) to avoid the
            // compiler picking a register we rewrite above.
            in("rsi") fixup,
            options(noreturn),
        );
    }
}

/// Call once at boot to detect SMAP support and set CR4.SMAP if available.
pub fn init_smap() {
    let has_smap = smap_supported();
    HAS_SMAP.store(has_smap, Ordering::Relaxed);
    if has_smap {
        unsafe {
            use x86_64::registers::control::Cr4;
            use x86_64::registers::control::Cr4Flags;
            Cr4::update(|flags| {
                flags.insert(Cr4Flags::SUPERVISOR_MODE_ACCESS_PREVENTION);
            });
        }
    }
}

/// Detect SMAP support via CPUID leaf 7 (EBX bit 20).
fn smap_supported() -> bool {
    // The previous hand-rolled asm destroyed the CPUID result: rustc
    // allocated the `out(reg)` operand to RBX itself, so "mov {0}, rbx"
    // compiled to a no-op and the `pop rbx` restored the stale caller
    // value. The compiler intrinsic handles RBX preservation correctly.
    #[cfg(target_arch = "x86_64")]
    {
        let features = core::arch::x86_64::__cpuid(7);
        (features.ebx & (1 << 20)) != 0
    }
    #[cfg(not(target_arch = "x86_64"))]
    false
}

#[inline(always)]
fn do_stac() {
    if HAS_SMAP.load(Ordering::Relaxed) {
        unsafe {
            core::arch::asm!("stac", options(nomem, nostack, preserves_flags));
        }
    }
}

#[inline(always)]
fn do_clac() {
    if HAS_SMAP.load(Ordering::Relaxed) {
        unsafe {
            core::arch::asm!("clac", options(nomem, nostack, preserves_flags));
        }
    }
}

/// Validates that a pointer range is within userspace limits.
/// On Vahi, userspace is currently below 0x0000_8000_0000_0000.
pub fn validate_ptr(ptr: *const u8, len: usize) -> bool {
    let start = ptr as u64;
    let end = match start.checked_add(len as u64) {
        Some(e) => e,
        None => return false,
    };

    let user_limit = 0x0000_8000_0000_0000;
    end <= user_limit
}

/// Core user-copy helper: validates pointers are in userspace, then performs
/// the copy with SMAP and nest tracking. Returns the failure code from
/// `user_copy_bytes` (0 = success, non-zero = fault).
unsafe fn do_user_copy(dst: *mut u8, src: *const u8, len: usize) -> usize {
    do_stac();
    crate::syscalls::get_per_cpu()
        .user_copy_nest
        .fetch_add(1, Ordering::Relaxed);
    let failed = user_copy_bytes(dst, src, len);
    crate::syscalls::get_per_cpu()
        .user_copy_nest
        .fetch_sub(1, Ordering::Relaxed);
    do_clac();
    failed
}

/// Safely copies data from userspace to a kernel buffer.
/// Returns Ok(()) if the address was valid and copy succeeded.
pub unsafe fn copy_from_user(dst: &mut [u8], src_ptr: *const u8) -> Result<(), ()> {
    if !validate_ptr(src_ptr, dst.len()) {
        return Err(());
    }

    if do_user_copy(dst.as_mut_ptr(), src_ptr, dst.len()) != 0 {
        return Err(());
    }
    Ok(())
}

/// Safely copies data from a kernel buffer to userspace.
pub unsafe fn copy_to_user(dst_ptr: *mut u8, src: &[u8]) -> Result<(), ()> {
    if !validate_ptr(dst_ptr, src.len()) {
        return Err(());
    }

    if do_user_copy(dst_ptr, src.as_ptr(), src.len()) != 0 {
        return Err(());
    }
    Ok(())
}

/// Copy a `T: Copy` struct into a userspace buffer, collapsing the repeated
/// `from_raw_parts(&T, size_of::<T>()) -> copy_to_user` idiom used by every
/// stat-family syscall.
///
/// # Safety
///
/// `dst_ptr` must point to a writable userspace region of at least
/// `size_of::<T>()` bytes (validated by `copy_to_user` -> `validate_ptr`).
/// `src` must be a valid, fully-initialized `T: Copy`.
#[inline]
pub unsafe fn copy_struct_to_user<T: Copy>(dst_ptr: *mut u8, src: &T) -> Result<(), ()> {
    let slice =
        core::slice::from_raw_parts(src as *const T as *const u8, core::mem::size_of::<T>());
    copy_to_user(dst_ptr, slice)
}

/// A wrapper for reading a string from userspace.
/// Returns error distinguishing fault, no NUL, and invalid UTF-8.
pub unsafe fn read_user_string(
    ptr: *const u8,
    max_len: usize,
) -> Result<alloc::string::String, crate::syscalls::user_access::UserStringError> {
    use crate::syscalls::user_access::UserStringError;
    if ptr.is_null() || max_len == 0 {
        return Err(UserStringError::Fault);
    }

    if !validate_ptr(ptr, max_len) {
        return Err(UserStringError::Fault);
    }

    let mut buf = alloc::vec![0u8; max_len];
    if do_user_copy(buf.as_mut_ptr(), ptr, max_len) != 0 {
        return Err(UserStringError::Fault);
    }

    let actual_len = match buf.iter().position(|&b| b == 0) {
        Some(pos) => pos,
        None => return Err(UserStringError::NoNul),
    };
    buf.truncate(actual_len);
    alloc::string::String::from_utf8(buf).map_err(|_| UserStringError::InvalidUtf8)
}
// --- Cross-crate bridge ---------------------------------------
// `vahi_syscalls::user_access` declares these Rust-ABI symbols for `vahi-net`
// and `vahi-vfs`. One definition in the kernel image, like
// `vahi_kernel_get_ticks` (kernel/src/interrupts/mod.rs:50): per-crate bodies
// would either duplicate the symbol or silently stub it.

#[no_mangle]
pub unsafe fn vahi_kernel_copy_from_user(dst: &mut [u8], src: *const u8) -> Result<(), ()> {
    // SAFETY: caller upholds the documented pointer contract; this body
    // performs the validated, fault-aware copy.
    unsafe { copy_from_user(dst, src) }
}

#[no_mangle]
pub unsafe fn vahi_kernel_copy_to_user(dst: *mut u8, src: &[u8]) -> Result<(), ()> {
    // SAFETY: same contract as `vahi_kernel_copy_from_user`.
    unsafe { copy_to_user(dst, src) }
}

#[no_mangle]
pub unsafe fn vahi_kernel_read_user_string(
    ptr: *const u8,
    max_len: usize,
) -> Result<alloc::string::String, crate::syscalls::user_access::UserStringError> {
    // SAFETY: same contract as `vahi_kernel_copy_from_user`.
    unsafe { read_user_string(ptr, max_len) }
}

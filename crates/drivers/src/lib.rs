//! # vahi-drivers — Device Drivers
//!
//! Hardware drivers for storage (NVMe, VirtIO-blk, AHCI, PATA),
//! networking (E1000, VirtIO-net), input (PS/2 keyboard/mouse),
//! graphics (VirtIO-GPU, BGA, console), audio (HDA), USB (xHCI/UHCI),
//! and watchdog. ~8,266 lines across 28 source files.
//!
//! ## Dependency Breaking
//!
//! ```text
//! Original:     drivers → interrupts (IRQ registration)
//! With traits:  drivers → vahi-types::Driver + vahi-types::InterruptController
//! ```
//!
//! ## Invariants
//!
//! - IRQ handlers must not allocate heap memory
//! - DMA buffers must be physically contiguous (buddy allocator)
//! - Driver probe is graceful — skip if device not present
//! - MMIO accesses use `read_volatile`/`write_volatile`
//! - DMA buffers must be cache-line aligned (64 bytes)

#![no_std]
#![allow(unused_variables)]
#![allow(clippy::result_unit_err, clippy::missing_safety_doc)]
#![allow(clippy::manual_range_contains, clippy::needless_range_loop)]
#![allow(clippy::identity_op, clippy::int_plus_one)]
#![allow(clippy::redundant_field_names, clippy::unnecessary_cast)]
#![allow(clippy::if_same_then_else, clippy::collapsible_match)]
#![allow(clippy::chunks_exact_to_as_chunks)]
#![allow(clippy::needless_question_mark, clippy::question_mark)]
#![allow(clippy::new_without_default)]

extern crate alloc;

/// Monotonic 100 Hz tick count (delegates to the kernel clock registered
/// in `vahi-types` — the single shared clock, no per-crate extern stubs).
pub fn get_ticks() -> u64 {
    vahi_types::get_ticks()
}

// ponytail: F2.2 — driver subsystems (audio/block/graphics/storage/usb) are the
// vahi-drivers crate surface not yet wired into the kernel probe path.
// Module-level `#[allow(dead_code)]` covers them; removal precondition = each
// driver wired into the probe table or deleted (see
// docs/decisions/ADR-029-syscall-module-lint-hygiene.md)

// x86_64-specific driver modules
#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub mod audio;
// block is portable: trait + registry use alloc/lazy_static/vahi-hal only
#[allow(dead_code)]
pub mod block;
#[cfg(target_arch = "x86_64")]
pub mod gpu; // virtio_gpu uses x86_64 graphics/serial
#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub mod graphics;
// input is portable: event queues use crossbeam_queue/lazy_static only
pub mod input;
#[cfg(target_arch = "x86_64")]
pub mod mouse; // PS/2 port I/O
#[cfg(target_arch = "x86_64")]
pub mod net; // e1000 is x86_64-specific
#[cfg(target_arch = "x86_64")]
pub mod ps2;
#[cfg(target_arch = "x86_64")]
pub mod rtc; // CMOS port I/O
#[cfg(target_arch = "x86_64")]
pub mod serial;
#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub mod storage;
#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub mod usb;
pub mod watchdog;

// ─── Block Device Trait ─────────────────────────────────────────────

/// Block device operations (abstracts NVMe, VirtIO-blk, AHCI, etc.)
pub trait BlockDevice: Send + Sync {
    /// Read blocks from the device.
    fn read_blocks(&self, lba: u64, count: u32, buf: &mut [u8]) -> Result<(), i32>;

    /// Write blocks to the device.
    fn write_blocks(&self, lba: u64, count: u32, buf: &[u8]) -> Result<(), i32>;

    /// Get the block size in bytes (typically 512 or 4096).
    fn block_size(&self) -> u32;

    /// Get the total number of blocks.
    fn block_count(&self) -> u64;

    /// Sync pending writes to disk.
    fn sync(&self) -> Result<(), i32>;
}

/// Network interface device operations (abstracts NICs).
pub trait NicDevice: Send + Sync {
    /// Get the MAC address.
    fn mac_address(&self) -> [u8; 6];

    /// Transmit a frame (caller provides the full Ethernet frame).
    fn transmit(&self, frame: &[u8]) -> Result<(), i32>;

    /// Check if a frame is available to receive.
    fn has_pending_frame(&self) -> bool;

    /// Receive the next frame.
    fn receive(&self, buf: &mut [u8]) -> Result<usize, i32>;

    /// Check if the link is up.
    fn is_link_up(&self) -> bool;

    /// Get the MTU.
    fn mtu(&self) -> u16;
}

// ─── Debug output shims ────────────────────────────────────────────
// These replace kernel-local `crate::println!` / `crate::serial_write`
// which live in the kernel crate and cannot be depended on here
// (circular dependency). They degrade gracefully when the underlying
// serial driver is not yet initialized.

#[cfg(target_arch = "x86_64")]
pub fn serial_write(msg: &str) {
    if crate::serial::is_initialized() {
        crate::serial::write_str(msg);
    }
}

#[cfg(target_arch = "aarch64")]
pub fn serial_write(msg: &str) {
    // QEMU virt maps the PL011 data register at 0x0900_0000.
    // PL011 register offsets: DR=0x00, FR=0x18 (flags), FR.TXFF=bit 5
    const UART_DR: *mut u8 = 0x0900_0000 as *mut u8;
    const UART_FR: *const u8 = 0x0900_0018 as *const u8;
    for &b in msg.as_bytes() {
        // Wait for TX FIFO not full (FR.TXFF = bit 5)
        // SAFETY: PL011 FR is a mapped MMIO register on the QEMU virt platform.
        while unsafe { core::ptr::read_volatile(UART_FR) } & (1 << 5) != 0 {
            core::hint::spin_loop();
        }
        // SAFETY: PL011 DR is a mapped MMIO register on the QEMU virt platform;
        // byte writes land in the transmit FIFO.
        unsafe { core::ptr::write_volatile(UART_DR, b) };
    }
}

#[cfg(target_arch = "riscv64")]
pub fn serial_write(msg: &str) {
    // QEMU virt maps the 16550 transmit holding register at 0x1000_0000.
    // 16550 register offsets: THR=0x00, LSR=0x05 (line status), LSR.THRE=bit 5
    const UART_THR: *mut u8 = 0x1000_0000 as *mut u8;
    const UART_LSR: *const u8 = 0x1000_0005 as *const u8;
    for &b in msg.as_bytes() {
        // Wait for THR empty (LSR.THRE = bit 5)
        // SAFETY: 16550 LSR is a mapped MMIO register on the QEMU virt platform.
        while unsafe { core::ptr::read_volatile(UART_LSR) } & (1 << 5) == 0 {
            core::hint::spin_loop();
        }
        // SAFETY: the 16550 THR is a mapped MMIO register on the QEMU virt
        // platform; byte writes land in the transmit FIFO.
        unsafe { core::ptr::write_volatile(UART_THR, b) };
    }
}

#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
)))]
pub fn serial_write(_msg: &str) {}

#[cfg(target_arch = "x86_64")]
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{
        let _s = alloc::format!($($arg)*);
        $crate::serial_write(&_s);
    }};
}

#[cfg(not(target_arch = "x86_64"))]
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{
        let _s = alloc::format!($($arg)*);
        $crate::serial_write(&_s);
    }};
}

#[cfg(target_arch = "x86_64")]
#[macro_export]
macro_rules! println {
    () => {
        $crate::serial_write("");
    };
    ($($arg:tt)*) => {
        $crate::print!($($arg)*);
        $crate::serial_write("");
    };
}

#[cfg(not(target_arch = "x86_64"))]
#[macro_export]
macro_rules! println {
    () => {
        $crate::serial_write("");
    };
    ($($arg:tt)*) => {
        $crate::print!($($arg)*);
        $crate::serial_write("");
    };
}

// ─── Stubs for not-yet-extracted kernel modules ────────────────────

/// Stub for kernel-local `get_cpu_id`.
#[cfg(feature = "smp")]
pub fn get_cpu_id() -> u32 {
    0
}

/// Stub for kernel-local `iommu_map`.
pub fn iommu_map(_bdf: u16, _virt: u64, _phys: u64, _len: u64, _flags: u32) {}

/// Stub for kernel-local `this_cpu_sched`.
pub fn this_cpu_sched() -> &'static vahi_hal::sync::IrqSafeMutex<
    Option<alloc::boxed::Box<dyn core::any::Any + Send + Sync>>,
> {
    static SCHED: vahi_hal::sync::IrqSafeMutex<
        Option<alloc::boxed::Box<dyn core::any::Any + Send + Sync>>,
    > = vahi_hal::sync::IrqSafeMutex::new(None);
    &SCHED
}

/// Stub for kernel-local `schedule`.
pub fn schedule() {
    core::hint::spin_loop();
}

/// Minimal thread status for USB poller stub.
pub enum ThreadStatus {
    Ready,
    Blocked,
    Running,
    Dying,
}

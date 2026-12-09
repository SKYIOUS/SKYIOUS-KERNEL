//! Platform information — architecture, CPU count, frequency, RAM size.
//!
//! Set once during boot, read by drivers and scheduler for configuration.

use crate::sync::IrqSafeMutex as Mutex;

/// Supported CPU architectures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformArch {
    /// x86_64 (AMD64)
    X86_64,
    /// AArch64 (ARM 64-bit)
    AArch64,
    /// RISC-V 64-bit
    RiscV64,
}

/// Hardware platform description, populated during early boot.
#[derive(Debug, Clone, Copy)]
pub struct PlatformInfo {
    /// CPU architecture.
    pub arch: PlatformArch,
    /// Number of CPUs (BSP + APs).
    pub cpu_count: usize,
    /// CPU frequency in Hz (from ACPI or TSC calibration).
    pub cpu_freq_hz: u64,
    /// Total physical RAM in bytes.
    pub ram_size: u64,
    /// Whether FPU is available.
    pub has_fpu: bool,
    /// Whether SIMD (SSE/AVX) is available.
    pub has_simd: bool,
    /// Whether TSC is invariant (runs at constant rate across C-states).
    pub tsc_invariant: bool,
    /// Boot time in timer ticks (for monotonic clock).
    pub boot_time_ticks: u64,
}

impl PlatformInfo {
    /// Default platform info (unknown hardware, single CPU).
    pub const fn unknown() -> Self {
        PlatformInfo {
            arch: PlatformArch::X86_64,
            cpu_count: 1,
            cpu_freq_hz: 0,
            ram_size: 0,
            has_fpu: false,
            has_simd: false,
            tsc_invariant: false,
            boot_time_ticks: 0,
        }
    }
}

/// Global platform info. Set once during boot.
static PLATFORM: Mutex<PlatformInfo> = Mutex::new(PlatformInfo::unknown());

/// Initialize the platform info (called once during boot).
pub fn init(info: PlatformInfo) {
    *PLATFORM.lock() = info;
}

/// Get the current platform info.
pub fn get() -> PlatformInfo {
    *PLATFORM.lock()
}

/// Update the CPU frequency in the platform info and in the registered timer.
///
/// This should be called after CPU frequency calibration (e.g., from TSC calibration)
/// to keep the platform info in sync with the timer.
///
/// Returns an error if `freq_hz` is less than 1 MHz.
pub fn set_cpu_frequency(freq_hz: u64) -> Result<(), &'static str> {
    if freq_hz < 1_000_000 {
        return Err("CPU frequency must be at least 1 MHz");
    }
    {
        let mut platform = PLATFORM.lock();
        platform.cpu_freq_hz = freq_hz;
    }
    // Not holding the platform lock here: `current_timer` takes its own.
    #[cfg(target_arch = "x86_64")]
    if let Some(tsc) = crate::timer::current_timer()
        .as_ref()
        .and_then(|t| t.as_any())
        .and_then(|a| a.downcast_ref::<crate::timer::TscTimer>())
    {
        tsc.set_frequency(freq_hz);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test: `PLATFORM` is process-global state.
    #[test]
    fn platform_info_round_trip_and_frequency_floor() {
        // Serialize with timer tests that also modify CURRENT_TIMER via set_cpu_frequency.
        let _guard = crate::TEST_GLOBAL_MUTEX.lock().unwrap();
        let unknown = get();
        assert_eq!(unknown.cpu_count, 1, "unknown() describes a single CPU");
        assert_eq!(unknown.cpu_freq_hz, 0);

        let mut info = PlatformInfo::unknown();
        info.arch = PlatformArch::RiscV64;
        info.cpu_count = 7;
        info.cpu_freq_hz = 2_400_000_000;
        info.ram_size = 1 << 30;
        info.has_fpu = true;
        info.tsc_invariant = true;
        info.boot_time_ticks = 42;
        init(info);

        let got = get();
        assert_eq!(got.arch, PlatformArch::RiscV64);
        assert_eq!(got.cpu_count, 7);
        assert_eq!(got.ram_size, 1 << 30);
        assert!(got.has_fpu);
        assert!(!got.has_simd);
        assert!(got.tsc_invariant);
        assert_eq!(got.boot_time_ticks, 42);

        assert_eq!(
            set_cpu_frequency(999_999),
            Err("CPU frequency must be at least 1 MHz")
        );
        assert_eq!(
            get().cpu_freq_hz,
            2_400_000_000,
            "a rejected update must not store anything"
        );
        assert_eq!(set_cpu_frequency(1_000_000), Ok(()));
        assert_eq!(get().cpu_freq_hz, 1_000_000);
    }
}

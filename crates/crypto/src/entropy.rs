use crate::sha256;
use core::sync::atomic::{AtomicU64, Ordering};

/// A robust entropy harvester for SARGA OS.
/// It mixes multiple sources of entropy to provide high-quality random seeds.
pub struct EntropyHarvester {
    pool: AtomicU64,
}

impl EntropyHarvester {
    pub const fn new() -> Self {
        EntropyHarvester {
            pool: AtomicU64::new(0),
        }
    }

    /// Adds entropy from a raw source.
    pub fn add_entropy(&self, val: u64) {
        // Simple mixing using a prime multiplier and XOR
        self.pool
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |old| {
                Some(old.wrapping_mul(0x9E3779B97F4A7C15).wrapping_add(val) ^ (val >> 13))
            })
            .ok();
    }

    /// Generates a 64-bit random value by harvesting available hardware sources.
    #[cfg(target_arch = "x86_64")]
    pub fn get_u64(&self) -> u64 {
        // 1. RDTSC (Always available)
        let lo: u32;
        let hi: u32;
        unsafe {
            core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nostack, preserves_flags));
        }
        let tsc = ((hi as u64) << 32) | (lo as u64);
        self.add_entropy(tsc);

        // 2. RDRAND (If supported — CPUID leaf 01h, ECX bit 30)
        let mut rdrand_val: u64 = 0;
        let success: u8;
        unsafe {
            let mut ecx: u32;
            core::arch::asm!(
                "push rbx",
                "mov eax, 1",
                "xor ecx, ecx",
                "cpuid",
                "mov {0:e}, ecx",
                "pop rbx",
                out(reg) ecx,
                out("eax") _, out("edx") _,
                options(nostack, preserves_flags)
            );
            if (ecx & (1 << 30)) != 0 {
                core::arch::asm!(
                    "rdrand {0}",
                    "setc {1}",
                    out(reg) rdrand_val,
                    out(reg_byte) success,
                    options(nostack, preserves_flags)
                );
            } else {
                success = 0;
            }
        }
        if success != 0 {
            self.add_entropy(rdrand_val);
        }

        // 3. Current pool value mixed with a hash
        let current = self.pool.load(Ordering::SeqCst);
        let mut hash_input = [0u8; 16];
        hash_input[..8].copy_from_slice(&current.to_le_bytes());
        hash_input[8..16].copy_from_slice(&tsc.to_le_bytes());

        let mut output = [0u8; 32];
        sha256(&hash_input, &mut output);
        let mut result = 0u64;
        for byte in output.iter().take(8) {
            result = (result << 8) | (*byte as u64);
        }

        self.add_entropy(result);
        result
    }

    /// aarch64 entropy source using CNTVCT_EL0 (generic timer counter) and RNDR if available.
    #[cfg(target_arch = "aarch64")]
    pub fn get_u64(&self) -> u64 {
        // 1. CNTVCT_EL0 - 64-bit system counter (generic timer)
        let tsc: u64;
        unsafe {
            core::arch::asm!("mrs {}, cntvct_el0", out(reg) tsc, options(nostack, preserves_flags));
        }
        self.add_entropy(tsc);

        // 2. RNDR (FEAT_RNG) - probe ID_AA64ISAR0_EL1.RNDR (bits 63:60)
        // Reading ID_AA64ISAR0_EL1 at EL1 is safe even without FEAT_RNG.
        let mut rndr_val: u64 = 0;
        let has_rng: bool;
        unsafe {
            let mut isar0: u64;
            core::arch::asm!("mrs {}, id_aa64isar0_el1", out(reg) isar0, options(nostack, preserves_flags));
            // RNDR field is bits 63:60; value 0 = not implemented, 1 = implemented
            has_rng = (isar0 >> 60) & 0xF != 0;
            if has_rng {
                // RNDR read; NZCV.Z set if no random number available.
                // Use cset to check NZCV.Z (1 = failure, 0 = success).
                let mut ok: u64 = 0;
                core::arch::asm!(
                    "rndr {}",
                    "cset {}, ne", // ne = NZCV.Z == 0 (success)
                    out(reg) rndr_val,
                    out(reg) ok,
                    options(nostack) // rndr modifies NZCV, so no preserves_flags
                );
                if ok != 0 {
                    self.add_entropy(rndr_val);
                } else {
                    // Retry once on failure
                    core::arch::asm!(
                        "rndr {}",
                        "cset {}, ne",
                        out(reg) rndr_val,
                        out(reg) ok,
                        options(nostack)
                    );
                    if ok != 0 {
                        self.add_entropy(rndr_val);
                    }
                }
            }
        }

        // 3. Current pool value mixed with a hash
        let current = self.pool.load(Ordering::SeqCst);
        let mut hash_input = [0u8; 16];
        hash_input[..8].copy_from_slice(&current.to_le_bytes());
        hash_input[8..16].copy_from_slice(&tsc.to_le_bytes());

        let mut output = [0u8; 32];
        sha256(&hash_input, &mut output);
        let mut result = 0u64;
        for byte in output.iter().take(8) {
            result = (result << 8) | (*byte as u64);
        }

        self.add_entropy(result);
        result
    }

    /// Fallback for RISC-V architectures with `time` CSR.
    #[cfg(any(target_arch = "riscv64", target_arch = "riscv32"))]
    pub fn get_u64(&self) -> u64 {
        let val: u64;
        // SAFETY: rdtime reads the unprivileged `time` CSR (RV64); it has no
        // side effects beyond advancing with the timer.
        unsafe {
            core::arch::asm!("rdtime {}", out(reg) val, options(nostack, preserves_flags));
        }
        self.add_entropy(val);

        let current = self.pool.load(Ordering::SeqCst);
        let mut hash_input = [0u8; 16];
        hash_input[..8].copy_from_slice(&current.to_le_bytes());
        hash_input[8..16].copy_from_slice(&val.to_le_bytes());

        let mut output = [0u8; 32];
        sha256(&hash_input, &mut output);
        let mut result = 0u64;
        for byte in output.iter().take(8) {
            result = (result << 8) | (*byte as u64);
        }

        self.add_entropy(result);
        result
    }
}

/// Fallback for architectures without a dedicated entropy instruction.
/// Uses pool mixing only; not suitable for security-sensitive uses.
#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64",
    target_arch = "riscv32"
)))]
pub fn get_u64(&self) -> u64 {
    let current = self.pool.load(Ordering::SeqCst);
    let mut hash_input = [0u8; 16];
    hash_input[..8].copy_from_slice(&current.to_le_bytes());
    hash_input[8..16].copy_from_slice(&0u64.to_le_bytes()); // No hardware timer

    let mut output = [0u8; 32];
    sha256(&hash_input, &mut output);
    let mut result = 0u64;
    for byte in output.iter().take(8) {
        result = (result << 8) | (*byte as u64);
    }

    self.add_entropy(result);
    result
}

impl Default for EntropyHarvester {
    fn default() -> Self {
        Self::new()
    }
}

pub static GLOBAL_ENTROPY: EntropyHarvester = EntropyHarvester::new();

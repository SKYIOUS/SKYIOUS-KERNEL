#![allow(dead_code)]
// ---------------------------------------------------------------------------
// Test Framework
// ---------------------------------------------------------------------------
//
// Simple test framework for no_std kernel testing. Tests are run during
// boot and results are printed via serial output.

pub mod abi_args;
pub mod apic_tests;
pub mod benchmarks;
pub mod contract_tests;
pub mod ebpf_termination;
pub mod ebpf_tests;
pub mod elf_dyn_bounds;
pub mod ext2_fs_tests;
pub mod futex_test;
pub mod fuzzer;
pub mod harness_tests;
pub mod init;
pub mod kaslr_mapping;
pub mod kaslr_relocation;
pub mod kernel_stress;
pub mod memory_tests;
pub mod mqueue_contract;
pub mod mqueue_semantics;
pub mod new_features;
pub mod panic_path_tests;
pub mod pata_read_test;
pub mod pd_base;
pub mod process_lifecycle_tests;
pub mod reloc_apply;
pub mod scheduler_tests;
pub mod security_tests;
pub mod skyfs_tests;
pub mod stress;
#[cfg(not(target_arch = "aarch64"))]
pub mod sync_tests;
pub mod userptr_contract;
#[cfg(target_arch = "x86_64")]
pub mod vdso_frame_refs;
#[cfg(target_arch = "x86_64")]
pub mod vdso_tests;
#[cfg(target_arch = "x86_64")]
pub mod vdso_unit_tests;
pub mod vfs_tests;

/// Test function signature
pub type TestFn = fn() -> Result<(), &'static str>;

/// Run all registered tests and print results.
/// APIC tests are now registered via the selftest framework (register_all).
pub fn run_all() {
    // No-op: all tests run through selftest::run_all() after register_all().
    // This function exists for backward compatibility with main.rs call sites.
}

/// Register every suite into the selftest (TAP) framework.
pub fn register_all() {
    apic_tests::register();
    ebpf_tests::register();
    skyfs_tests::register();
    new_features::register_all();
    ext2_fs_tests::register();
    futex_test::register_all();
    vfs_tests::register();
    memory_tests::register();
    scheduler_tests::register();
    security_tests::register();
    stress::register();
    fuzzer::register();
    // T-00 harness validation demos. The registered variant is selected at
    // build time via VAHI_SELFTEST_MODE; the default registers only the
    // deterministic-pass test, so normal builds are unaffected.
    #[cfg(feature = "self_test")]
    harness_tests::register();
    benchmarks::register();
    contract_tests::register();
    mqueue_contract::register();
    mqueue_semantics::register();
    panic_path_tests::register();
    #[cfg(not(target_arch = "aarch64"))]
    sync_tests::register();
    process_lifecycle_tests::register();
    userptr_contract::register();
    abi_args::register();
    #[cfg(target_arch = "x86_64")]
    vdso_unit_tests::register();
    #[cfg(target_arch = "x86_64")]
    vdso_tests::register();
    elf_dyn_bounds::register();
    kernel_stress::register();
    kaslr_mapping::register();
    pd_base::register();
    reloc_apply::register();
    ebpf_termination::register();
    kaslr_relocation::register();
}

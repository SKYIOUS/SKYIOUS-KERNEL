//! Kernel boot gate: the only oracle for kernel behaviour from host Rust.
//!
//! The kernel is a bare-metal binary whose test suite is TAP output from
//! `selftest::run_all()` in QEMU, so `#[test]` cannot observe it directly.
//! This test builds the kernel from the current source tree, wraps it in a
//! Limine image and requires the QEMU gate to report a clean TAP summary.
//!
//! Opt-in: it needs `qemu-system-x86_64` and Python on PATH, and boots a
//! kernel, so it only runs when `VAHI_QEMU_GATE=1`. A plain `cargo test` is
//! unaffected.
//!
//! This is what makes
//! `cargo mutants --in-place --package vahi_kernel --test-package builder --baseline skip`
//! meaningful: the mutated kernel is compiled and booted by the test itself.
//! The baseline is skipped because it would build the kernel package for the
//! host, which this crate cannot do.
//!
//! Environment:
//! - `VAHI_QEMU_GATE`: set to any value to run the gate.
//! - `VAHI_KERNEL_TARGET_DIR`: kernel build dir, kept warm across runs
//!   (default `<workspace>/target/qemu-gate`).
//! - `VAHI_KERNEL_BUILD_JOBS`: `cargo build --jobs` (default 8).
//! - `VAHI_QEMU_TIMEOUT`: wall clock for one boot (default 120s).

use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root(manifest_dir: &Path) -> PathBuf {
    manifest_dir
        .parent()
        .expect("builder crate lives in the workspace root")
        .to_path_buf()
}

fn env_or(key: &str, default: impl Into<String>) -> String {
    std::env::var(key).unwrap_or_else(|_| default.into())
}

fn run(command: &mut Command, what: &str) -> String {
    let out = command
        .output()
        .unwrap_or_else(|e| panic!("spawn {what}: {e}"));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "{what} failed (exit {:?})\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        out.status.code()
    );
    stdout
}

#[test]
fn tap_selftest_gate() {
    if std::env::var_os("VAHI_QEMU_GATE").is_none() {
        eprintln!("skipped: set VAHI_QEMU_GATE=1 to boot the kernel in QEMU");
        return;
    }

    let root = workspace_root(Path::new(env!("CARGO_MANIFEST_DIR")));
    let kernel_dir = root.join("kernel");
    let target_dir = PathBuf::from(env_or(
        "VAHI_KERNEL_TARGET_DIR",
        root.join("target/qemu-gate").display().to_string(),
    ));
    let jobs = env_or("VAHI_KERNEL_BUILD_JOBS", "8");
    let timeout = env_or("VAHI_QEMU_TIMEOUT", "120");
    let python = env_or("PYTHON", "python");
    let cargo = env_or("CARGO", "cargo");

    // `cargo rustc ... -- --cap-lints=allow`: mutants routinely leave unused
    // locals behind, and the crate's `#![deny(warnings)]` would report that as
    // a compile failure. Relaxing lint levels lets the self-tests - not the
    // linter - decide whether a mutant survives.
    run(
        Command::new(cargo)
            .arg("rustc")
            .arg("--package")
            .arg("vahi_kernel")
            .arg("--bin")
            .arg("vahi_kernel")
            .args(["--jobs", &jobs, "--release"])
            .args(["--target", "x86_64-unknown-none"])
            .args(["--features", "self_test"])
            .args(["--", "--cap-lints=allow"])
            .current_dir(&kernel_dir)
            .env("CARGO_TARGET_DIR", &target_dir),
        "kernel build",
    );

    let kernel = target_dir.join("x86_64-unknown-none/release/vahi_kernel");
    assert!(
        kernel.is_file(),
        "kernel artifact missing: {}",
        kernel.display()
    );

    let image = target_dir.join("bootimage.bin");
    run(
        Command::new(&python)
            .arg(root.join("builder/build_limine_image.py"))
            .arg("--kernel")
            .arg(&kernel)
            .arg("--output")
            .arg(&image)
            .current_dir(&root),
        "image build",
    );

    let gate = run(
        Command::new(&python)
            .arg(root.join("tests/run_qemu_tests.py"))
            .arg("--image")
            .arg(&image)
            .args(["--timeout", &timeout])
            .args(["--qemu-extra", "-vga none"])
            .current_dir(&root),
        "QEMU self-test gate",
    );
    assert!(
        gate.contains("RESULT: PASS") && gate.contains(", 0 failed"),
        "self-test gate did not report a clean pass:\n{gate}"
    );
}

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
    if std::env::var("VAHI_QEMU_GATE").as_deref() != Ok("1") {
        eprintln!("skipped: set VAHI_QEMU_GATE=1 to boot the kernel in QEMU");
        return;
    }

    let root = workspace_root(Path::new(env!("CARGO_MANIFEST_DIR")));
    let kernel_dir = root.join("kernel");
    let target_dir_str = env_or(
        "VAHI_KERNEL_TARGET_DIR",
        root.join("target/qemu-gate").display().to_string(),
    );
    let target_dir = if Path::new(&target_dir_str).is_absolute() {
        PathBuf::from(target_dir_str)
    } else {
        kernel_dir.join(&target_dir_str).canonicalize().unwrap_or_else(|_| kernel_dir.join(target_dir_str))
    };
    let jobs = env_or("VAHI_KERNEL_BUILD_JOBS", "8");
    let timeout = env_or("VAHI_QEMU_TIMEOUT", "120");
    let python = env_or("PYTHON", "python");
    let python = if python == "python" && !Command::new("python").arg("--version").output().is_ok() {
        "python3"
    } else {
        &python
    };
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

    // Use a unique image per run to avoid races when multiple gate runs share target_dir
    let unique_image = target_dir.join(format!("bootimage_{}.bin", std::process::id()));
    struct ImageGuard {
        path: std::path::PathBuf,
    }
    impl Drop for ImageGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
    let _guard = ImageGuard { path: unique_image.clone() };

    run(
        Command::new(python)
            .arg(root.join("builder/build_limine_image.py"))
            .arg("--kernel")
            .arg(&kernel)
            .arg("--output")
            .arg(&unique_image)
            .current_dir(&root),
        "image build",
    );

    let log_file = target_dir.join("qemu_gate_run.log");
    let gate = run(
        Command::new(python)
            .arg(root.join("tests/run_qemu_tests.py"))
            .arg("--image")
            .arg(&unique_image)
            .args(["--timeout", &timeout])
            .args(["--qemu-extra", "-vga none"])
            .arg("--expect-count")
            .arg("auto")
            .arg("--log")
            .arg(&log_file)
            .current_dir(&root),
        "QEMU self-test gate",
    );
    assert!(
        gate.contains("RESULT: PASS") && gate.contains(", 0 failed"),
        "self-test gate did not report a clean pass:\n{gate}"
    );
}

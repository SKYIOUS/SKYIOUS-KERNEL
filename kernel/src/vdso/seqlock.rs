//! Seqlock implementation for vDSO data synchronization.
//!
//! Provides generic read/write operations for seqlock-protected data.
//! Uses the standard seqlock protocol: odd seq = writing, even seq = consistent.

use core::sync::atomic::{AtomicU64, Ordering};

/// Generic seqlock write operation.
/// Increments the sequence counter to odd (writer entering), executes the closure,
/// then increments to even (writer done). Uses Release ordering for proper memory ordering.
#[inline]
pub fn seqlock_write(seq: &AtomicU64, f: impl FnOnce()) {
    // seq = odd: writer entering. Release orders prior stores before the increment.
    seq.fetch_add(1, Ordering::Release);
    f();
    // seq = even: writer done. Release orders data stores before the increment.
    seq.fetch_add(1, Ordering::Release);
}

/// Generic seqlock read operation.
/// Returns the result of the closure if the seqlock was consistent (even seq, no writer in progress).
/// Returns None if a writer was active (odd seq) or a write occurred during the read.
/// Uses Acquire ordering for proper memory ordering.
///
/// Not IRQ-safe: spins if writer active. Only for userspace/thread-context readers.
#[inline]
pub fn seqlock_read<R>(seq: &AtomicU64, mut f: impl FnMut() -> R) -> Option<R> {
    loop {
        let seq_val = seq.load(Ordering::Acquire);
        if seq_val & 1 != 0 {
            core::hint::spin_loop();
            continue; // Writer in progress
        }
        let result = f();
        let seq2 = seq.load(Ordering::Acquire);
        if seq_val == seq2 && seq_val.is_multiple_of(2) {
            return Some(result);
        }
        // Writer was active, retry
        core::hint::spin_loop();
    }
}

/// IRQ-safe seqlock read operation.
/// Returns the result of the closure if the seqlock was consistent (even seq, no writer in progress).
/// Returns None if a writer was active (odd seq) — does NOT spin.
/// Uses Acquire ordering for proper memory ordering.
///
/// IRQ-safe: returns immediately if writer active. For interrupt-context readers.
#[inline]
#[allow(dead_code)]
pub fn seqlock_read_irq_safe<R>(seq: &AtomicU64, f: impl FnOnce() -> R) -> Option<R> {
    let seq_val = seq.load(Ordering::Acquire);
    if seq_val & 1 != 0 {
        return None; // Writer in progress, can't spin in IRQ
    }
    let result = f();
    let seq2 = seq.load(Ordering::Acquire);
    if seq_val == seq2 && seq_val.is_multiple_of(2) {
        return Some(result);
    }
    None // Writer became active during read
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicU64;

    #[test]
    fn test_seqlock_write_read() {
        let seq = AtomicU64::new(0);
        let mut data = 0u64;

        seqlock_write(&seq, || {
            data = 42;
        });
        let result = seqlock_read(&seq, || data);
        assert_eq!(result, Some(42));

        seqlock_write(&seq, || {
            data = 84;
        });
        let result = seqlock_read(&seq, || data);
        assert_eq!(result, Some(84));
    }

    #[test]
    fn test_seqlock_read_irq_safe() {
        let seq = AtomicU64::new(0);
        let mut data = 0u64;

        seqlock_write(&seq, || {
            data = 42;
        });
        let result = seqlock_read_irq_safe(&seq, || data);
        assert_eq!(result, Some(42));

        // During write, should return None
        // Can't easily test concurrent write without threads, but we can test odd seq
        seq.store(1, Ordering::Release); // odd = writing
        let result = seqlock_read_irq_safe(&seq, || data);
        assert_eq!(result, None);
    }
}

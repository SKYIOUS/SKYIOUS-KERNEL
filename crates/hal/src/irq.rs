//! Interrupt controller abstraction.
//!
//! Provides a trait-based interface for IRQ controllers (APIC, GIC, etc.)
//! and global registration so drivers can route interrupts without
//! depending on a specific hardware implementation.

use crate::sync::IrqSafeMutex as Mutex;
use alloc::sync::Arc;

/// Hardware IRQ vector number (0-255).
pub type IrqVector = u8;

/// Trigger mode for an interrupt line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrqTrigger {
    /// Edge-triggered: fires on voltage transition.
    Edge,
    /// Level-triggered: fires while voltage is asserted.
    Level,
}

/// Signal polarity for an interrupt line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrqPolarity {
    /// Active-high (default for most devices).
    ActiveHigh,
    /// Active-low (common for PCI INTx).
    ActiveLow,
}

/// Abstract interrupt controller operations.
///
/// Implemented by the APIC (x86) or GIC (ARM) subsystems.
pub trait InterruptController: Send + Sync {
    /// Send End-Of-Interrupt for the given vector.
    fn eoi(&self, vector: IrqVector);

    /// Mask or unmask an IRQ line.
    fn mask_irq(&self, irq: u8, masked: bool);

    /// Route a PCI IRQ to a specific interrupt vector.
    fn route_pci_irq(&self, bus: u8, device: u8, pin: u8, vector: IrqVector);

    /// Set the CPU affinity mask for an interrupt vector.
    fn set_affinity(&self, vector: IrqVector, cpu_mask: u64);

    /// Get a unique identifier for this controller instance.
    fn controller_id(&self) -> u32;

    /// Enable the interrupt controller on this CPU.
    ///
    /// # Safety
    ///
    /// Must be called with interrupts disabled and only once per CPU during boot.
    unsafe fn enable_cpu(&self);
}

/// Global interrupt controller instance. Set once during boot.
static CURRENT_IRQ_CONTROLLER: Mutex<Option<Arc<dyn InterruptController>>> = Mutex::new(None);

/// Register the system's interrupt controller.
pub fn register_controller(ctrl: Arc<dyn InterruptController>) {
    *CURRENT_IRQ_CONTROLLER.lock() = Some(ctrl);
}

/// Get the registered interrupt controller, if any.
pub fn get_controller() -> Option<Arc<dyn InterruptController>> {
    CURRENT_IRQ_CONTROLLER.lock().clone()
}

/// Send End-Of-Interrupt for the given vector through the registered controller.
pub fn eoi(vector: IrqVector) {
    if let Some(ref ctrl) = *CURRENT_IRQ_CONTROLLER.lock() {
        ctrl.eoi(vector);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use core::sync::atomic::{AtomicU64, Ordering};

    struct FakeController {
        eoi_total: AtomicU64,
        id: u32,
    }

    impl InterruptController for FakeController {
        fn eoi(&self, vector: IrqVector) {
            self.eoi_total.fetch_add(vector as u64, Ordering::SeqCst);
        }
        fn mask_irq(&self, _irq: u8, _masked: bool) {}
        fn route_pci_irq(&self, _bus: u8, _device: u8, _pin: u8, _vector: IrqVector) {}
        fn set_affinity(&self, _vector: IrqVector, _cpu_mask: u64) {}
        fn controller_id(&self) -> u32 {
            self.id
        }
        unsafe fn enable_cpu(&self) {}
    }

    /// One test: the registered controller is process-global state.
    #[test]
    fn controller_registration_and_eoi_forwarding() {
        // Serialize with other tests that modify global IRQ controller state.
        let _guard = crate::TEST_GLOBAL_MUTEX.lock().unwrap();
        eoi(9);
        assert!(
            get_controller().is_none(),
            "no controller is registered before one is supplied"
        );

        let ctrl = Arc::new(FakeController {
            eoi_total: AtomicU64::new(0),
            id: 0x5A5,
        });
        register_controller(ctrl.clone());

        let got = get_controller().expect("controller must stay registered");
        assert_eq!(got.controller_id(), 0x5A5);

        eoi(3);
        eoi(4);
        assert_eq!(
            ctrl.eoi_total.load(Ordering::SeqCst),
            7,
            "eoi must forward the vector to the registered controller"
        );
        // Reset to avoid leaking state to other tests.
        register_controller(Arc::new(FakeController {
            eoi_total: AtomicU64::new(0),
            id: 0,
        }));
    }
}

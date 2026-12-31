use crate::arch::cpu::{disable_interrupts, enable_interrupts, interrupts_enabled};
use crate::sync::spinlock::Spinlock;

/// Pre-state = interrupts disabled. After lock/unlock, IF must be restored
pub fn irq_restore_when_disabled() {
    let entry = interrupts_enabled();

    // Establish the desired pre-acquisition state explicitly.
    disable_interrupts();
    assert_kernel!(!interrupts_enabled(), "IF disabled before acquire");

    let l = Spinlock::new(0u64);
    {
        let _g = l.lock();
        // The lock disables interrupts while held.
        assert_kernel!(
            !interrupts_enabled(),
            "IF disabled while held (disabled pre-state)"
        );
    }
    // Restored to the disabled pre-acquisition state.
    assert_kernel!(
        !interrupts_enabled(),
        "IF restored to disabled after release"
    );

    // Leave the CPU interrupt state as we found it.
    if entry {
        enable_interrupts();
    } else {
        disable_interrupts();
    }
}

/// Pre-state = interrupts enabled. The lock must disable IF while held, and
pub fn irq_restore_when_enabled() {
    let entry = interrupts_enabled();

    // Establish the desired pre-acquisition state explicitly.
    enable_interrupts();
    assert_kernel!(interrupts_enabled(), "IF enabled before acquire");

    let l = Spinlock::new(0u64);
    {
        let _g = l.lock();
        // The lock disables interrupts while held, regardless of pre-state.
        assert_kernel!(
            !interrupts_enabled(),
            "IF disabled while held (enabled pre-state)"
        );
    }
    // Restored to the enabled pre-acquisition state.
    assert_kernel!(interrupts_enabled(), "IF restored to enabled after release");

    // Leave the CPU interrupt state as we found it.
    if entry {
        enable_interrupts();
    } else {
        disable_interrupts();
    }
}

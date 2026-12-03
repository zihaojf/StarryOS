//! Task APIs for single-task configuration.

/// For single-task situation, we just relax the CPU and wait for incoming
/// interrupts.
pub fn yield_now() {
    #[cfg(feature = "profile")]
    crate::profile::inc_task_yield();
    if cfg!(feature = "irq") {
        #[cfg(feature = "profile")]
        axhal::profile::on_idle_enter();
        axhal::asm::wait_for_irqs();
        #[cfg(feature = "profile")]
        axhal::profile::on_idle_exit();
    } else {
        core::hint::spin_loop();
    }
}

/// For single-task situation, we just busy wait for the given duration.
pub fn sleep(dur: core::time::Duration) {
    axhal::time::busy_wait(dur);
}

/// For single-task situation, we just busy wait until reaching the given
/// deadline.
pub fn sleep_until(deadline: axhal::time::TimeValue) {
    axhal::time::busy_wait_until(deadline);
}

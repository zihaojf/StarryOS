use alloc::{boxed::Box, vec::Vec};

use axhal::time::{TimeValue, wall_time};
use kernel_guard::NoPreemptIrqSave;

percpu_static! {
    TIMER_CALLBACKS: Vec<Box<dyn Fn(TimeValue) + Send + Sync>> = Vec::new(),
}

percpu_static! {
    PERIODIC_CALLBACK: bool = false,
}

#[cfg(all(not(feature = "smp"), feature = "sched-rr", not(feature = "sched-cfs")))]
pub(crate) fn needs_periodic_tick() -> bool {
    unsafe { PERIODIC_CALLBACK.read_current_raw() }
}

/// Registers a callback requiring periodic timer interrupts on this CPU.
pub fn register_timer_callback<F>(callback: F)
where
    F: Fn(TimeValue) + Send + Sync + 'static,
{
    let _guard = NoPreemptIrqSave::new();
    unsafe { PERIODIC_CALLBACK.write_current_raw(true) };
    crate::run_queue::peer_ready();
    register_timer_irq_callback(callback);
}

/// Registers a callback function to be called on each physical timer interrupt.
pub fn register_timer_irq_callback<F>(callback: F)
where
    F: Fn(TimeValue) + Send + Sync + 'static,
{
    let _g = NoPreemptIrqSave::new();
    unsafe {
        TIMER_CALLBACKS
            .current_ref_mut_raw()
            .push(Box::new(callback))
    };
}

pub(crate) fn check_events() {
    for callback in unsafe { TIMER_CALLBACKS.current_ref_raw().iter() } {
        callback(wall_time());
    }
    crate::future::check_timer_events();
}

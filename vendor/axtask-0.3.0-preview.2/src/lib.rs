//! [ArceOS](https://github.com/arceos-org/arceos) task management module.
//!
//! This module provides primitives for task management, including task
//! creation, scheduling, sleeping, termination, etc. The scheduler algorithm
//! is configurable by cargo features.
//!
//! # Cargo Features
//!
//! - `multitask`: Enable multi-task support. If it's enabled, complex task
//!   management and scheduling is used, as well as more task-related APIs.
//!   Otherwise, only a few APIs with naive implementation is available.
//! - `irq`: Interrupts are enabled. If this feature is enabled, timer-based
//!   APIs can be used, such as [`sleep`], [`sleep_until`], and
//!   [`WaitQueue::wait_timeout`].
//! - `preempt`: Enable preemptive scheduling.
//! - `sched-fifo`: Use the [FIFO cooperative scheduler][1]. It also enables the
//!   `multitask` feature if it is enabled. This feature is enabled by default,
//!   and it can be overriden by other scheduler features.
//! - `sched-rr`: Use the [Round-robin preemptive scheduler][2]. It also enables
//!   the `multitask` and `preempt` features if it is enabled.
//! - `sched-cfs`: Use the [Completely Fair Scheduler][3]. It also enables the
//!   the `multitask` and `preempt` features if it is enabled.
//!
//! [1]: axsched::FifoScheduler
//! [2]: axsched::RRScheduler
//! [3]: axsched::CFScheduler

#![cfg_attr(not(test), no_std)]
#![feature(doc_cfg)]
#![feature(linkage)]

#[cfg(test)]
mod tests;

#[cfg(feature = "profile")]
pub mod profile {
    use core::sync::atomic::{AtomicU64, Ordering};

    pub(crate) static PIPE_RESERVED: AtomicU64 = AtomicU64::new(0);
    pub(crate) static PIPE_DISPATCHED: AtomicU64 = AtomicU64::new(0);
    pub(crate) static TASK_REUSED: AtomicU64 = AtomicU64::new(0);
    pub(crate) static STACK_REUSED: AtomicU64 = AtomicU64::new(0);

    /// Recycled scheduling objects and kernel stacks.
    pub fn task_reuse() -> (u64, u64) {
        (TASK_REUSED.load(Ordering::Relaxed), STACK_REUSED.load(Ordering::Relaxed))
    }

    pub(crate) static REAP_PASSES: AtomicU64 = AtomicU64::new(0);
    pub(crate) static REAP_SCANNED: AtomicU64 = AtomicU64::new(0);
    pub(crate) static REAP_REQUEUED: AtomicU64 = AtomicU64::new(0);

    /// Slow passes (including GC), tasks examined and tasks still pinned.
    pub fn reap_stats() -> (u64, u64, u64) {
        (
            REAP_PASSES.load(Ordering::Relaxed),
            REAP_SCANNED.load(Ordering::Relaxed),
            REAP_REQUEUED.load(Ordering::Relaxed),
        )
    }

    pub(crate) static LOCAL_BLOCKS: AtomicU64 = AtomicU64::new(0);

    /// Local blocks, reservations, and direct dispatches. A reservation may
    /// cross a sampling boundary or be returned to the normal ready queue.
    pub fn pipe_handoffs() -> (u64, u64, u64) {
        (
            LOCAL_BLOCKS.load(Ordering::Relaxed),
            PIPE_RESERVED.load(Ordering::Relaxed),
            PIPE_DISPATCHED.load(Ordering::Relaxed),
        )
    }

    static CTX_SWITCH_COUNT: AtomicU64 = AtomicU64::new(0);
    static TASK_YIELD_COUNT: AtomicU64 = AtomicU64::new(0);

    #[inline(always)]
    pub(crate) fn inc_ctx_switch() {
        CTX_SWITCH_COUNT.fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn inc_task_yield() {
        TASK_YIELD_COUNT.fetch_add(1, Ordering::Relaxed);
    }

    pub fn ctx_switch_count() -> u64 {
        CTX_SWITCH_COUNT.load(Ordering::Relaxed)
    }

    pub fn task_yield_count() -> u64 {
        TASK_YIELD_COUNT.load(Ordering::Relaxed)
    }

    pub fn reset() {
        PIPE_RESERVED.store(0, Ordering::Relaxed);
        PIPE_DISPATCHED.store(0, Ordering::Relaxed);
        LOCAL_BLOCKS.store(0, Ordering::Relaxed);
        TASK_REUSED.store(0, Ordering::Relaxed);
        STACK_REUSED.store(0, Ordering::Relaxed);
        REAP_PASSES.store(0, Ordering::Relaxed);
        REAP_SCANNED.store(0, Ordering::Relaxed);
        REAP_REQUEUED.store(0, Ordering::Relaxed);
        CTX_SWITCH_COUNT.store(0, Ordering::Relaxed);
        TASK_YIELD_COUNT.store(0, Ordering::Relaxed);
    }
}

cfg_if::cfg_if! {
    if #[cfg(feature = "multitask")] {
        #[macro_use]
        extern crate log;
        extern crate alloc;

        #[macro_use]
        mod run_queue;
        mod task;
        mod api;
        mod wait_queue;

        #[cfg(feature = "irq")]
        mod timers;

        #[cfg(feature = "multitask")]
        pub mod future;

        #[doc(cfg(feature = "multitask"))]
        pub use self::api::*;
        pub use self::api::{sleep, sleep_until, yield_now};
    } else {
        mod api_s;
        pub use self::api_s::{sleep, sleep_until, yield_now};
    }
}

#![no_std]

extern crate alloc;

mod fs;
mod mount;
mod node;
pub mod path;
mod types;

pub use fs::*;
pub use mount::*;
pub use node::*;
pub use types::*;

#[cfg(feature = "profile")]
pub mod profile {
    use core::sync::atomic::{AtomicU64, Ordering};

    static DENTRY_HIT: AtomicU64 = AtomicU64::new(0);
    static DENTRY_MISS: AtomicU64 = AtomicU64::new(0);

    #[inline(always)]
    pub(crate) fn inc_dentry_hit() {
        DENTRY_HIT.fetch_add(1, Ordering::Relaxed);
    }

    #[inline(always)]
    pub(crate) fn inc_dentry_miss() {
        DENTRY_MISS.fetch_add(1, Ordering::Relaxed);
    }

    pub fn dentry_hit() -> u64 {
        DENTRY_HIT.load(Ordering::Relaxed)
    }

    pub fn dentry_miss() -> u64 {
        DENTRY_MISS.load(Ordering::Relaxed)
    }

    pub fn reset() {
        DENTRY_HIT.store(0, Ordering::Relaxed);
        DENTRY_MISS.store(0, Ordering::Relaxed);
    }
}

pub type VfsError = axerrno::AxError;
pub type VfsResult<T> = Result<T, VfsError>;

use spin::{Mutex, MutexGuard};

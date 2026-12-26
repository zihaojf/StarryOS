//! The core functionality of a monolithic kernel, including loading user
//! programs and managing processes.

#![no_std]
#![feature(likely_unlikely)]
#![feature(bstr)]
#![allow(missing_docs)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

extern crate alloc;
extern crate axruntime;

#[macro_use]
extern crate axlog;

pub mod entry;

mod config;
#[cfg(all(feature = "dbo", any(target_arch = "riscv64", target_arch = "loongarch64")))]
mod dbo;
mod file;
mod mm;
pub mod profile;
mod pseudofs;
mod syscall;
mod task;
mod time;

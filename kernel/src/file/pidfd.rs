use alloc::{
    borrow::Cow,
    sync::{Arc, Weak},
};
use core::{
    sync::atomic::{AtomicBool, Ordering},
    task::Context,
};

use axerrno::{AxError, AxResult};
use axpoll::{IoEvents, PollSet, Pollable};

use crate::{
    file::FileLike,
    task::{ProcessData, Thread},
};

pub struct PidFd {
    proc_data: Weak<ProcessData>,
    exit_event: Arc<PollSet>,
    thread_exit: Option<Arc<AtomicBool>>,
    target_tid: u32,

    non_blocking: AtomicBool,
}
impl PidFd {
    pub fn new_process(proc_data: &Arc<ProcessData>) -> Self {
        Self {
            proc_data: Arc::downgrade(proc_data),
            exit_event: proc_data.exit_event.clone(),
            thread_exit: None,
            target_tid: proc_data.proc.pid(),

            non_blocking: AtomicBool::new(false),
        }
    }

    pub fn new_thread(thread: &Thread, tid: u32) -> Self {
        let watch = thread.watch_exit();
        Self {
            proc_data: Arc::downgrade(&thread.proc_data),
            exit_event: watch.event,
            thread_exit: Some(watch.exited),
            target_tid: tid,

            non_blocking: AtomicBool::new(false),
        }
    }

    pub fn target_tid(&self) -> u32 {
        self.target_tid
    }

    pub fn process_data(&self) -> AxResult<Arc<ProcessData>> {
        // For threads, the pidfd is invalid once the thread exits, even if its
        // process is still alive.
        if let Some(thread_exit) = &self.thread_exit
            && thread_exit.load(Ordering::Acquire)
        {
            return Err(AxError::NoSuchProcess);
        }
        self.proc_data.upgrade().ok_or(AxError::NoSuchProcess)
    }
}
impl FileLike for PidFd {
    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[pidfd]".into()
    }

    fn set_nonblocking(&self, nonblocking: bool) -> AxResult {
        self.non_blocking.store(nonblocking, Ordering::Release);
        Ok(())
    }

    fn nonblocking(&self) -> bool {
        self.non_blocking.load(Ordering::Acquire)
    }
}

impl Pollable for PidFd {
    fn poll(&self) -> IoEvents {
        // The process may still have live references after its last
        // thread exited. A thread pidfd follows only the selected thread.
        let exited = match &self.thread_exit {
            Some(flag) => flag.load(Ordering::Acquire),
            None => self.proc_data.upgrade().is_none_or(|p| p.proc.is_zombie()),
        };
        if exited { IoEvents::IN } else { IoEvents::empty() }
    }

    fn register(&self, context: &mut Context<'_>, events: IoEvents) {
        if events.contains(IoEvents::IN) {
            self.exit_event.register(context.waker());
        }
    }
}

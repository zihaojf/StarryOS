mod epoll;
mod poll;
mod select;

use alloc::sync::Arc;
use core::task::Context;

use axpoll::{IoEvents, Pollable};
use smallvec::SmallVec;

pub use self::{epoll::*, poll::*, select::*};
use crate::file::FileLike;

struct PollFile {
    file: Arc<dyn FileLike>,
    events: IoEvents,
    index: usize,
}

#[derive(Default)]
struct FdPollSet(SmallVec<[PollFile; 8]>);
impl Pollable for FdPollSet {
    fn poll(&self) -> IoEvents {
        unreachable!()
    }

    fn register(&self, context: &mut Context<'_>, _events: IoEvents) {
        // HUP/ERR 必须始终能被唤醒：注册掩码 ≠ 关注位，否则“先睡后关闭”收不到唤醒。
        let mut network_registered = 0u64;
        for entry in &self.0 {
            let mut events = entry.events;
            if events.contains(IoEvents::RDNORM) {
                events |= IoEvents::IN;
            }
            if events.contains(IoEvents::WRNORM) {
                events |= IoEvents::OUT;
            }
            entry.file.register_in_batch(context, events, &mut network_registered);
        }
    }
}

use alloc::vec;
use core::task::Waker;

use axpoll::PollSet;
use smoltcp::{
    storage::{PacketBuffer, PacketMetadata},
    time::Instant,
    wire::IpAddress,
};

use crate::{
    consts::{LOOPBACK_MTU, SOCKET_BUFFER_SIZE},
    device::Device,
};

pub(crate) static LOOPBACK_POLL: PollSet = PollSet::new();

pub struct LoopbackDevice {
    buffer: PacketBuffer<'static, ()>,
}
impl LoopbackDevice {
    pub fn new() -> Self {
        let buffer = PacketBuffer::new(
            vec![PacketMetadata::EMPTY; SOCKET_BUFFER_SIZE],
            vec![0u8; LOOPBACK_MTU * SOCKET_BUFFER_SIZE],
        );
        Self { buffer }
    }
}

impl Device for LoopbackDevice {
    fn name(&self) -> &str {
        "lo"
    }

    fn recv(&mut self, buffer: &mut PacketBuffer<'static, ()>, _timestamp: Instant) -> bool {
        if self.buffer.is_empty() {
            return false;
        }
        if buffer.is_empty() {
            // Both queues have identical capacities. Hand all pending frames to
            // the router at once, retaining its empty storage for the next burst.
            core::mem::swap(buffer, &mut self.buffer);
            return true;
        }
        self.buffer.dequeue().ok().is_some_and(|(_, rx_buf)| {
            buffer
                .enqueue(rx_buf.len(), ())
                .unwrap()
                .copy_from_slice(rx_buf);
            true
        })
    }

    fn send(&mut self, next_hop: IpAddress, packet: &[u8], _timestamp: Instant) -> bool {
        match self.buffer.enqueue(packet.len(), ()) {
            Ok(tx_buf) => {
                tx_buf.copy_from_slice(packet);
                LOOPBACK_POLL.wake();
                true
            }
            Err(_) => {
                warn!(
                    "Loopback device buffer is full, dropping packet to {}",
                    next_hop
                );
                false
            }
        }
    }

    fn take_tx_batch(&mut self, frames: &mut PacketBuffer<'static, ()>) -> bool {
        if !self.buffer.is_empty() {
            return false;
        }
        core::mem::swap(frames, &mut self.buffer);
        LOOPBACK_POLL.wake();
        true
    }

    fn register_waker(&self, waker: &Waker) {
        LOOPBACK_POLL.register(waker);
    }
}

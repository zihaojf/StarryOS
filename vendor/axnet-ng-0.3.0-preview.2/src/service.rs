use alloc::sync::Arc;
use core::task::Waker;

use axhal::time::{NANOS_PER_MICROS, TimeValue, wall_time_nanos};
use axpoll::PollSet;
use axtask::future::{TimerFuture, arm_timer};
use smoltcp::{
    iface::{Interface, SocketSet},
    time::Instant,
    wire::{HardwareAddress, IpAddress, IpListenEndpoint},
};

use crate::{SOCKET_SET, router::Router};

fn now() -> Instant {
    Instant::from_micros_const((wall_time_nanos() / NANOS_PER_MICROS) as i64)
}

pub struct Service {
    pub iface: Interface,
    router: Router,
    timeout: Option<(TimeValue, TimerFuture)>,
    timer_waiters: Arc<PollSet>,
}
impl Service {
    pub fn new(mut router: Router) -> Self {
        let config = smoltcp::iface::Config::new(HardwareAddress::Ip);
        let iface = Interface::new(config, &mut router, now());

        Self {
            iface,
            router,
            timeout: None,
            timer_waiters: Arc::new(PollSet::new()),
        }
    }

    pub fn poll(&mut self, sockets: &mut SocketSet) -> bool {
        let timestamp = now();

        self.router.poll(timestamp);
        self.iface.poll(timestamp, &mut self.router, sockets);
        self.router.dispatch(timestamp)
    }

    fn source_route(&self, dst_addr: &IpAddress) -> &crate::router::Rule {
        self.router.table.lookup(dst_addr)
            .unwrap_or_else(|| panic!("no route to destination: {dst_addr}"))
    }

    pub fn get_source_address(&self, dst_addr: &IpAddress) -> IpAddress {
        self.source_route(dst_addr).src
    }

    // Select a source and its device while the caller holds one service lock.
    // Only identical lookup keys can safely reuse a route with overlapping rules.
    pub(crate) fn connect_device(&self, bound: &mut IpListenEndpoint, dst: &IpAddress) -> u32 {
        if bound.addr.is_none() {
            let route = self.source_route(dst);
            bound.addr = Some(route.src);
            if route.src == *dst {
                return 1u32 << route.dev;
            }
        }
        self.device_mask_for(bound)
    }

    pub fn device_mask_for(&self, endpoint: &IpListenEndpoint) -> u32 {
        match endpoint.addr {
            Some(addr) => self
                .router
                .table
                .lookup(&addr)
                .map_or(0, |it| 1u32 << it.dev),
            None => u32::MAX,
        }
    }

    pub fn register_waker(&mut self, mask: u32, waker: &Waker, include_loopback: bool) {
        let now_ns = wall_time_nanos();
        let now_inst = Instant::from_micros_const((now_ns / NANOS_PER_MICROS) as i64);
        let next = self.iface.poll_at(now_inst, &SOCKET_SET.inner.lock());

        let mut wake_now = false;
        if let Some(t) = next {
            let next = TimeValue::from_micros(t.total_micros() as _);
            let now_val = TimeValue::from_nanos(now_ns);
            if next <= now_val {
                wake_now = true;
            } else {
                // The service shares a single timer across sockets. Moving its
                // deadline forward must not lose the other sockets' wakeups.
                self.timer_waiters.register(waker);
                let keep_existing = self.timeout.as_ref()
                    .is_some_and(|(d, _)| *d > now_val && *d <= next);
                if !keep_existing {
                    self.timeout = None;
                    let notify = Waker::from(self.timer_waiters.clone());
                    if let Some(timer) = arm_timer(next, &notify) {
                        self.timeout = Some((next, timer));
                    } else {
                        notify.wake();
                    }
                }
            }
        }

        for (i, device) in self.router.devices.iter().enumerate() {
            if mask & (1 << i) != 0 && (include_loopback || device.name() != "lo") {
                device.register_waker(waker);
            }
        }
        if wake_now {
            waker.wake_by_ref();
        }
    }
}

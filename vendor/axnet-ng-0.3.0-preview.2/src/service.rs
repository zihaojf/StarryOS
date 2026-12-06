use alloc::boxed::Box;
use core::{
    pin::Pin,
    task::{Context, Waker},
};

use axhal::time::{NANOS_PER_MICROS, TimeValue, wall_time_nanos};
use axtask::future::sleep_until;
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
    timeout: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    timeout_deadline: Option<TimeValue>,
    timeout_waker: Option<Waker>,
}
impl Service {
    pub fn new(mut router: Router) -> Self {
        let config = smoltcp::iface::Config::new(HardwareAddress::Ip);
        let iface = Interface::new(config, &mut router, now());

        Self {
            iface,
            router,
            timeout: None,
            timeout_deadline: None,
            timeout_waker: None,
        }
    }

    pub fn poll(&mut self, sockets: &mut SocketSet) -> bool {
        let timestamp = now();

        self.router.poll(timestamp);
        self.iface.poll(timestamp, &mut self.router, sockets);
        self.router.dispatch(timestamp)
    }

    pub fn get_source_address(&self, dst_addr: &IpAddress) -> IpAddress {
        let Some(rule) = self.router.table.lookup(dst_addr) else {
            panic!("no route to destination: {dst_addr}");
        };
        rule.src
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

        if let Some(t) = next {
            let next = TimeValue::from_micros(t.total_micros() as _);
            let now_val = TimeValue::from_nanos(now_ns);
            let same_timer = self.timeout.is_some()
                && next > now_val
                && self.timeout_deadline == Some(next)
                && self
                    .timeout_waker
                    .as_ref()
                    .is_some_and(|w| w.will_wake(waker));

            if !same_timer {
                // drop old timeout future
                self.timeout = None;
                self.timeout_deadline = Some(next);
                self.timeout_waker = Some(waker.clone());

                let mut fut = Box::pin(sleep_until(next));
                let mut cx = Context::from_waker(waker);

                if fut.as_mut().poll(&mut cx).is_ready() {
                    self.timeout_deadline = None;
                    self.timeout_waker = None;
                    waker.wake_by_ref();
                    return;
                } else {
                    self.timeout = Some(fut);
                }
            }
        }

        for (i, device) in self.router.devices.iter().enumerate() {
            if mask & (1 << i) != 0 && (include_loopback || device.name() != "lo") {
                device.register_waker(waker);
            }
        }
    }
}

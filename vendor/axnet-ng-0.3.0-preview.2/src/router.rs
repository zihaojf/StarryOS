use alloc::{boxed::Box, vec, vec::Vec};

use smoltcp::{
    iface::SocketSet,
    phy::{DeviceCapabilities, Medium},
    storage::PacketMetadata,
    time::Instant,
    wire::{
        IpAddress, IpCidr, IpProtocol, IpVersion, Ipv4Address, Ipv4Packet, Ipv6Packet, TcpPacket,
    },
};

use crate::{
    LISTEN_TABLE,
    consts::{LOOPBACK_MTU, SOCKET_BUFFER_SIZE, STANDARD_MTU},
    device::Device,
};

#[derive(Debug)]
pub struct Rule {
    pub filter: IpCidr,
    pub via: Option<IpAddress>,
    pub dev: usize,
    pub src: IpAddress,
}

impl Rule {
    pub fn new(filter: IpCidr, via: Option<IpAddress>, dev: usize, src: IpAddress) -> Self {
        Self {
            filter,
            via,
            dev,
            src,
        }
    }
}

type PacketBuffer = smoltcp::storage::PacketBuffer<'static, ()>;

// TODO(mivik): optimize
pub struct RouteTable {
    rules: Vec<Rule>,
}
impl RouteTable {
    pub fn new() -> Self {
        Self { rules: Vec::new() }
    }

    pub fn add_rule(&mut self, rule: Rule) {
        let idx = self
            .rules
            .binary_search_by(|it| rule.filter.prefix_len().cmp(&it.filter.prefix_len()))
            .unwrap_or_else(|idx| idx);
        self.rules.insert(idx, rule);
    }

    pub fn lookup(&self, dst: &IpAddress) -> Option<&Rule> {
        self.rules
            .iter()
            .find(|rule| rule.filter.contains_addr(dst))
    }
}

pub struct Router {
    local_tcp_progress: bool,
    local_burst: u8,
    rx_buffer: PacketBuffer,
    tx_buffer: PacketBuffer,
    // Set only when every queued frame has the same IPv4 loopback endpoints.
    local_batch: Option<(Ipv4Address, Ipv4Address)>,
    pub(crate) devices: Vec<Box<dyn Device>>,
    pub(crate) table: RouteTable,
}
impl Router {
    pub fn new() -> Self {
        let rx_buffer = PacketBuffer::new(
            vec![PacketMetadata::EMPTY; SOCKET_BUFFER_SIZE],
            vec![0u8; LOOPBACK_MTU * SOCKET_BUFFER_SIZE],
        );
        let tx_buffer = PacketBuffer::new(
            vec![PacketMetadata::EMPTY; SOCKET_BUFFER_SIZE],
            vec![0u8; LOOPBACK_MTU * SOCKET_BUFFER_SIZE],
        );
        Self {
            local_tcp_progress: false,
            local_burst: 0,
            rx_buffer,
            tx_buffer,
            local_batch: None,
            devices: Vec::new(),
            table: RouteTable::new(),
        }
    }

    pub fn add_rule(&mut self, rule: Rule) {
        self.table.add_rule(rule);
    }

    pub fn add_device(&mut self, device: Box<dyn Device>) -> usize {
        self.devices.push(device);
        self.devices.len() - 1
    }

    pub fn poll(&mut self, timestamp: Instant) {
        let skip_ext = (self.local_burst & 63) != 0;
        for dev in &mut self.devices {
            if skip_ext && dev.name() != "lo" {
                continue;
            }
            while !self.rx_buffer.is_full() && dev.recv(&mut self.rx_buffer, timestamp) {}
        }
    }

    pub fn dispatch(&mut self, timestamp: Instant) -> bool {
        let progressed = core::mem::take(&mut self.local_tcp_progress);
        if progressed {
            self.local_burst = self.local_burst.wrapping_add(1);
            crate::device::LOOPBACK_POLL.wake();
        }
        let mut poll_next = false;
        if let Some((src, dst)) = self.local_batch.take() {
            if let Some(rule) = self.table.lookup(&IpAddress::Ipv4(dst)) {
                if rule.via.is_none()
                    && rule.src == IpAddress::Ipv4(src)
                    && self.devices[rule.dev].take_tx_batch(&mut self.tx_buffer)
                {
                    self.local_burst = self.local_burst.wrapping_add(1);
                    return true;
                }
            }
        }
        if !progressed && self.tx_buffer.is_empty() {
            self.local_burst = 0;
        }
        while let Ok(((), packet)) = self.tx_buffer.dequeue() {
            match IpVersion::of_packet(packet).expect("got invalid IP packet") {
                IpVersion::Ipv4 => {
                    let packet = smoltcp::wire::Ipv4Packet::new_checked(packet)
                        .expect("got invalid IPv4 packet");
                    let dst_addr = IpAddress::Ipv4(packet.dst_addr());
                    if packet.dst_addr().is_broadcast() {
                        let buf = packet.into_inner();
                        for dev in &mut self.devices {
                            poll_next |= dev.send(dst_addr, buf, timestamp);
                        }
                    } else {
                        let Some(rule) = self.table.lookup(&dst_addr) else {
                            warn!("No route found for destination: {}", dst_addr);
                            continue;
                        };
                        assert_eq!(rule.src, IpAddress::Ipv4(packet.src_addr()));

                        let next_hop = rule.via.unwrap_or(dst_addr);
                        let dev = &mut self.devices[rule.dev];
                        poll_next |= dev.send(next_hop, packet.into_inner(), timestamp);
                    }
                }
                IpVersion::Ipv6 => {
                    let packet = smoltcp::wire::Ipv6Packet::new_checked(packet)
                        .expect("got invalid IPv6 packet");
                    let dst_addr = IpAddress::Ipv6(packet.dst_addr());
                    if packet.dst_addr().is_multicast() {
                        let buf = packet.into_inner();
                        for dev in &mut self.devices {
                            poll_next |= dev.send(dst_addr, buf, timestamp);
                        }
                    } else {
                        let Some(rule) = self.table.lookup(&dst_addr) else {
                            warn!("No route found for destination: {}", dst_addr);
                            continue;
                        };
                        assert_eq!(rule.src, IpAddress::Ipv6(packet.src_addr()));

                        let next_hop = rule.via.unwrap_or(dst_addr);
                        let dev = &mut self.devices[rule.dev];
                        poll_next |= dev.send(next_hop, packet.into_inner(), timestamp);
                    }
                }
            }
        }
        poll_next
    }
}

pub struct TxToken<'a> {
    queue: &'a mut PacketBuffer,
    local_batch: &'a mut Option<(Ipv4Address, Ipv4Address)>,
}

impl smoltcp::phy::TxToken for TxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let first = self.queue.is_empty();
        let frame = self.queue.enqueue(len, ()).expect("transmit queue full");
        let result = f(frame);
        if first || self.local_batch.is_some() {
            let endpoints = if IpVersion::of_packet(frame) == Ok(IpVersion::Ipv4) {
                Ipv4Packet::new_checked(&*frame).ok().and_then(|ip| {
                    ip.dst_addr()
                        .is_loopback()
                        .then(|| (ip.src_addr(), ip.dst_addr()))
                })
            } else {
                None
            };
            if first || *self.local_batch != endpoints {
                *self.local_batch = if first { endpoints } else { None };
            }
        }
        result
    }
}

fn snoop_tcp_packet(buf: &[u8], sockets: &mut SocketSet<'_>) {
    let (protocol, src_addr, dst_addr, payload) = match IpVersion::of_packet(buf).unwrap() {
        IpVersion::Ipv4 => {
            let packet = Ipv4Packet::new_unchecked(buf);
            (
                packet.next_header(),
                IpAddress::Ipv4(packet.src_addr()),
                IpAddress::Ipv4(packet.dst_addr()),
                packet.payload(),
            )
        }
        IpVersion::Ipv6 => {
            let packet = Ipv6Packet::new_unchecked(buf);
            (
                packet.next_header(),
                IpAddress::Ipv6(packet.src_addr()),
                IpAddress::Ipv6(packet.dst_addr()),
                packet.payload(),
            )
        }
    };
    if protocol == IpProtocol::Tcp {
        let tcp_packet = TcpPacket::new_unchecked(payload);
        let src_addr = (src_addr, tcp_packet.src_port()).into();
        let dst_addr = (dst_addr, tcp_packet.dst_port()).into();
        let is_first = tcp_packet.syn() && !tcp_packet.ack();
        if is_first {
            LISTEN_TABLE.incoming_tcp_packet(src_addr, dst_addr, sockets);
        }
    }
}

pub struct RxToken<'a>(&'a [u8]);

impl<'a> smoltcp::phy::RxToken for RxToken<'a> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(self.0)
    }

    fn preprocess(&self, sockets: &mut SocketSet) {
        snoop_tcp_packet(self.0, sockets);
    }
}

impl smoltcp::phy::Device for Router {
    type RxToken<'a> = RxToken<'a>;
    type TxToken<'a> = TxToken<'a>;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if self.rx_buffer.is_empty() || self.tx_buffer.is_full() {
            None
        } else {
            Some((
                RxToken(self.rx_buffer.dequeue().unwrap().1),
                TxToken {
                    queue: &mut self.tx_buffer,
                    local_batch: &mut self.local_batch,
                },
            ))
        }
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        if self.tx_buffer.is_full() {
            None
        } else {
            Some(TxToken {
                queue: &mut self.tx_buffer,
                local_batch: &mut self.local_batch,
            })
        }
    }

    fn begin_local_tcp(&mut self, addr: IpAddress, ip_len: usize) -> bool {
        // Preserve ordering with frames already queued for the regular stack.
        if ip_len > LOOPBACK_MTU || !self.rx_buffer.is_empty() || !self.tx_buffer.is_empty() {
            return false;
        }
        let Some(rule) = self.table.lookup(&addr) else { return false };
        if rule.via.is_some() || rule.src != addr || self.devices[rule.dev].name() != "lo" {
            return false;
        }
        self.local_tcp_progress = true;
        true
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = STANDARD_MTU;
        caps.loopback_ip_mtu = Some(LOOPBACK_MTU);
        caps.max_burst_size = Some(SOCKET_BUFFER_SIZE);
        caps
    }
}

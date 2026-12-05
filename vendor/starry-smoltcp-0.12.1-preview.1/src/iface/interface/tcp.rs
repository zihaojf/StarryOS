use super::*;

use crate::socket::tcp::Socket;

impl InterfaceInner {
    // The sender keeps its TX data for retransmission. The peer's normal TCP
    // state machine copies that data straight into its RX ring while both
    // sockets are exclusively borrowed. Only an immediate ACK may need a frame.
    pub(super) fn deliver_local_tcp<'s, 'sockets: 's>(
        &mut self,
        device: &mut (impl Device + ?Sized),
        peers: impl Iterator<Item = &'s mut crate::iface::socket_set::SocketStorage<'sockets>>,
        ip: &IpRepr,
        tcp: &TcpRepr,
        fresh_data: bool,
        _backing: crate::socket::tcp::LocalTcpBacking<'_>,
    ) -> Option<Option<Packet<'static>>> {
        // An in-order pure ACK can update the established peer before the next
        // socket transmits. Queuing it would force that data through IP as well.
        let pure_ack = tcp.payload.is_empty() && tcp.control == TcpControl::None
            && tcp.ack_number.is_some();
        if (!pure_ack && (tcp.payload.is_empty() || !fresh_data)) || tcp.ack_number.is_none()
            || !matches!(tcp.control, TcpControl::None | TcpControl::Psh)
            || ip.src_addr() != ip.dst_addr()
            || !core::net::IpAddr::from(ip.dst_addr()).is_loopback()
        {
            return None;
        }
        let mut receiver = None;
        for slot in peers {
            let Some(item) = &mut slot.inner else { continue };
            match &mut item.socket {
                #[cfg(feature = "socket-raw")]
                crate::socket::Socket::Raw(_) => return None,
                crate::socket::Socket::Tcp(sock) if sock.accepts(self, ip, tcp) => {
                    if receiver.is_some() || !sock.accepts_local_data(tcp) {
                        return None;
                    }
                    receiver = Some(sock);
                }
                _ => {}
            }
        }
        let receiver = receiver?;
        if !device.begin_local_tcp(ip.dst_addr(), ip.buffer_len()) {
            return None;
        }
        let mut tcp = *tcp;
        Packet::limit_tcp_window(ip, &self.caps, &mut tcp);
        let reply = if pure_ack {
            receiver.process(self, ip, &tcp)
        } else {
            receiver.process_local_data(self, ip, &tcp, #[cfg(all(feature = "alloc", target_has_atomic = "ptr"))] _backing)
        };
        Some(reply.map(|(ip, ack)| Packet::new(ip, IpPayload::Tcp(ack))))
    }

    pub(crate) fn process_tcp<'frame>(
        &mut self,
        sockets: &mut SocketSet,
        ip_repr: IpRepr,
        ip_payload: &'frame [u8],
    ) -> Option<Packet<'frame>> {
        let (src_addr, dst_addr) = (ip_repr.src_addr(), ip_repr.dst_addr());
        let tcp_packet = check!(TcpPacket::new_checked(ip_payload));
        let tcp_repr = check!(TcpRepr::parse(
            &tcp_packet,
            &src_addr,
            &dst_addr,
            &self.caps.checksum
        ));

        for tcp_socket in sockets
            .items_mut()
            .filter_map(|i| Socket::downcast_mut(&mut i.socket))
        {
            if tcp_socket.accepts(self, &ip_repr, &tcp_repr) {
                return tcp_socket
                    .process(self, &ip_repr, &tcp_repr)
                    .map(|(ip, tcp)| Packet::new(ip, IpPayload::Tcp(tcp)));
            }
        }

        if tcp_repr.control == TcpControl::Rst
            || ip_repr.dst_addr().is_unspecified()
            || ip_repr.src_addr().is_unspecified()
        {
            // Never reply to a TCP RST packet with another TCP RST packet. We also never want to
            // send a TCP RST packet with unspecified addresses.
            None
        } else {
            // The packet wasn't handled by a socket, send a TCP RST packet.
            let (ip, tcp) = tcp::Socket::rst_reply(&ip_repr, &tcp_repr);
            Some(Packet::new(ip, IpPayload::Tcp(tcp)))
        }
    }
}

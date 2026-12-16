//! The virtual LAN's DHCP server (RFC 2131), which leases one address.
//!
//! The server answers the DHCP client messages it finds in the frames the module
//! sends: from the client port to the server port, addressed to the router or
//! broadcast. It unicasts an ACK to a client that already has its address
//! (`ciaddr`), and broadcasts every other reply, which RFC 2131 §4.1 allows for a
//! server that cannot unicast to a client without an address. The lease runs on
//! the station's clock: an ACK starts or renews it, and it expires unless renewed
//! in time. DHCPINFORM gets no answer: the module asks for a lease, so it has no
//! address configured by hand.

use std::net::Ipv4Addr;
use std::time::Duration;

use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    DHCP_CLIENT_PORT, DHCP_SERVER_PORT, DhcpMessageType, DhcpPacket, DhcpRepr, EthernetAddress,
    EthernetFrame, EthernetProtocol, EthernetRepr, IpAddress, IpProtocol, Ipv4Packet, Ipv4Repr,
    UdpPacket, UdpRepr,
};

/// TTL of the server's replies.
const HOP_LIMIT: u8 = 64;

/// The addresses and lease the server hands out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lease {
    /// The address leased to the module.
    pub address: Ipv4Addr,
    /// The subnet mask.
    pub subnet_mask: Ipv4Addr,
    /// The router, also offered as the DNS server.
    pub router: Ipv4Addr,
    /// The lease time in seconds.
    pub seconds: u32,
}

/// A change in who holds the lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseChange {
    /// The client at `client` accepted the lease.
    Bound {
        /// The client's hardware address.
        client: [u8; 6],
        /// The leased address.
        address: Ipv4Addr,
    },
    /// The client released or declined the lease.
    Ended {
        /// The client's hardware address.
        client: [u8; 6],
    },
    /// The lease ran out without a renewal.
    Expired {
        /// The client's hardware address.
        client: [u8; 6],
    },
}

/// What the server made of a frame from the module.
#[derive(Debug, Default)]
pub struct Handled {
    /// The frame to send back, if any.
    pub reply: Option<Vec<u8>>,
    /// A change in who holds the lease.
    pub change: Option<LeaseChange>,
}

/// A DHCP server with a single address to lease.
#[derive(Debug, Clone)]
pub struct DhcpServer {
    lease: Lease,
    server_mac: EthernetAddress,
    /// The client that holds the lease, and when the lease runs out on the
    /// station's clock.
    holder: Option<(EthernetAddress, Duration)>,
}

impl DhcpServer {
    /// A server at `lease.router` with hardware address `server_mac`.
    #[must_use]
    pub fn new(lease: Lease, server_mac: [u8; 6]) -> Self {
        Self {
            lease,
            server_mac: EthernetAddress(server_mac),
            holder: None,
        }
    }

    /// The address leased to a client that accepted it, if any.
    #[must_use]
    pub fn bound_address(&self) -> Option<Ipv4Addr> {
        self.holder.map(|_| self.lease.address)
    }

    /// Ends the lease if it ran out by `now` on the station's clock.
    pub fn expire(&mut self, now: Duration) -> Option<LeaseChange> {
        let (client, expires) = self.holder?;
        if now < expires {
            return None;
        }
        self.holder = None;
        Some(LeaseChange::Expired { client: client.0 })
    }

    /// Handles `frame`, received at `now` on the station's clock, if it carries a
    /// DHCP client message for this server. Returns `None` for any other frame,
    /// which belongs to the router's TCP/IP stack.
    #[must_use]
    pub fn handle(&mut self, frame: &[u8], now: Duration) -> Option<Handled> {
        let ethernet = EthernetFrame::new_checked(frame).ok()?;
        if ethernet.ethertype() != EthernetProtocol::Ipv4 {
            return None;
        }
        let checksums = ChecksumCapabilities::default();
        let packet = Ipv4Packet::new_checked(ethernet.payload()).ok()?;
        let ip = Ipv4Repr::parse(&packet, &checksums).ok()?;
        if ip.next_header != IpProtocol::Udp {
            return None;
        }
        let datagram = UdpPacket::new_checked(packet.payload()).ok()?;
        let to_us = ip.dst_addr == self.lease.router || ip.dst_addr == Ipv4Addr::BROADCAST;
        if datagram.src_port() != DHCP_CLIENT_PORT
            || datagram.dst_port() != DHCP_SERVER_PORT
            || !to_us
        {
            return None;
        }
        let source = IpAddress::Ipv4(ip.src_addr);
        let destination = IpAddress::Ipv4(ip.dst_addr);
        if UdpRepr::parse(&datagram, &source, &destination, &checksums).is_err() {
            return Some(Handled::default());
        }
        let Ok(message) = DhcpPacket::new_checked(datagram.payload()) else {
            return Some(Handled::default());
        };
        let Ok(request) = DhcpRepr::parse(&message) else {
            return Some(Handled::default());
        };
        Some(self.answer(&request, now))
    }

    fn answer(&mut self, request: &DhcpRepr<'_>, now: Duration) -> Handled {
        let client = request.client_hardware_address;
        let for_us = request
            .server_identifier
            .is_none_or(|server| server == self.lease.router);
        let holder = self.holder.map(|(holder, _)| holder);
        let held_by_other = holder.is_some_and(|holder| holder != client);
        match request.message_type {
            DhcpMessageType::Discover if !held_by_other => Handled {
                reply: Some(self.reply(request, DhcpMessageType::Offer)),
                change: None,
            },
            DhcpMessageType::Request if for_us => {
                let wanted = request
                    .requested_ip
                    .or_else(|| (!request.client_ip.is_unspecified()).then_some(request.client_ip));
                if wanted == Some(self.lease.address) && !held_by_other {
                    let change = (holder != Some(client)).then_some(LeaseChange::Bound {
                        client: client.0,
                        address: self.lease.address,
                    });
                    let seconds = Duration::from_secs(u64::from(self.lease.seconds));
                    self.holder = Some((client, now.saturating_add(seconds)));
                    Handled {
                        reply: Some(self.reply(request, DhcpMessageType::Ack)),
                        change,
                    }
                } else {
                    Handled {
                        reply: Some(self.reply(request, DhcpMessageType::Nak)),
                        change: None,
                    }
                }
            }
            DhcpMessageType::Release | DhcpMessageType::Decline
                if for_us && holder == Some(client) =>
            {
                self.holder = None;
                Handled {
                    reply: None,
                    change: Some(LeaseChange::Ended { client: client.0 }),
                }
            }
            _ => Handled::default(),
        }
    }

    /// Builds an OFFER, ACK or NAK frame answering `request`: an ACK to a client
    /// that has its address goes to that address, anything else is broadcast.
    fn reply(&self, request: &DhcpRepr<'_>, message_type: DhcpMessageType) -> Vec<u8> {
        let offer = message_type != DhcpMessageType::Nak;
        let lease = &self.lease;
        let unicast = message_type == DhcpMessageType::Ack
            && !request.client_ip.is_unspecified()
            && request.relay_agent_ip.is_unspecified();
        let dhcp = DhcpRepr {
            message_type,
            transaction_id: request.transaction_id,
            secs: 0,
            client_hardware_address: request.client_hardware_address,
            client_ip: if message_type == DhcpMessageType::Ack {
                request.client_ip
            } else {
                Ipv4Addr::UNSPECIFIED
            },
            your_ip: if offer {
                lease.address
            } else {
                Ipv4Addr::UNSPECIFIED
            },
            server_ip: Ipv4Addr::UNSPECIFIED,
            router: offer.then_some(lease.router),
            subnet_mask: offer.then_some(lease.subnet_mask),
            relay_agent_ip: request.relay_agent_ip,
            broadcast: request.broadcast,
            requested_ip: None,
            client_identifier: None,
            server_identifier: Some(lease.router),
            parameter_request_list: None,
            dns_servers: offer.then(|| std::iter::once(lease.router).collect()),
            max_size: None,
            lease_duration: offer.then_some(lease.seconds),
            renew_duration: None,
            rebind_duration: None,
            additional_options: &[],
        };
        let udp = UdpRepr {
            src_port: DHCP_SERVER_PORT,
            dst_port: DHCP_CLIENT_PORT,
        };
        let ip = Ipv4Repr {
            src_addr: lease.router,
            dst_addr: if unicast {
                request.client_ip
            } else {
                Ipv4Addr::BROADCAST
            },
            next_header: IpProtocol::Udp,
            payload_len: udp.header_len() + dhcp.buffer_len(),
            hop_limit: HOP_LIMIT,
        };
        let ethernet = EthernetRepr {
            src_addr: self.server_mac,
            dst_addr: if unicast {
                request.client_hardware_address
            } else {
                EthernetAddress::BROADCAST
            },
            ethertype: EthernetProtocol::Ipv4,
        };
        let mut bytes = vec![0; ethernet.buffer_len() + ip.buffer_len() + ip.payload_len];
        let mut frame = EthernetFrame::new_unchecked(&mut bytes[..]);
        ethernet.emit(&mut frame);
        let checksums = ChecksumCapabilities::default();
        let mut packet = Ipv4Packet::new_unchecked(frame.payload_mut());
        ip.emit(&mut packet, &checksums);
        let mut datagram = UdpPacket::new_unchecked(packet.payload_mut());
        udp.emit(
            &mut datagram,
            &IpAddress::Ipv4(ip.src_addr),
            &IpAddress::Ipv4(ip.dst_addr),
            dhcp.buffer_len(),
            |payload| {
                dhcp.emit(&mut DhcpPacket::new_unchecked(payload))
                    .expect("the buffer has room for the message");
            },
            &checksums,
        );
        bytes
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const LEASE: Lease = Lease {
        address: Ipv4Addr::new(192, 168, 0, 100),
        subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
        router: Ipv4Addr::new(192, 168, 0, 1),
        seconds: 86_400,
    };
    const SERVER_MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
    const CLIENT: EthernetAddress = EthernetAddress([0; 6]);

    /// A client message, as a frame from the client port to the server port.
    #[derive(Debug, Clone, Copy)]
    struct Message {
        client: EthernetAddress,
        message_type: DhcpMessageType,
        requested_ip: Option<Ipv4Addr>,
        server_identifier: Option<Ipv4Addr>,
        /// `ciaddr`, and the IPv4 source address.
        client_ip: Ipv4Addr,
        destination: Ipv4Addr,
        source_port: u16,
    }

    impl Message {
        /// A broadcast message from a client without an address.
        fn new(
            client: EthernetAddress,
            message_type: DhcpMessageType,
            requested_ip: Option<Ipv4Addr>,
            server_identifier: Option<Ipv4Addr>,
        ) -> Self {
            Self {
                client,
                message_type,
                requested_ip,
                server_identifier,
                client_ip: Ipv4Addr::UNSPECIFIED,
                destination: Ipv4Addr::BROADCAST,
                source_port: DHCP_CLIENT_PORT,
            }
        }

        /// A RENEWING client's request, unicast to the server (RFC 2131 §4.4.5).
        fn renewal() -> Self {
            Self {
                client_ip: LEASE.address,
                destination: LEASE.router,
                ..Self::new(CLIENT, DhcpMessageType::Request, None, None)
            }
        }

        fn frame(&self) -> Vec<u8> {
            let dhcp = DhcpRepr {
                message_type: self.message_type,
                transaction_id: 0x1234_5678,
                secs: 0,
                client_hardware_address: self.client,
                client_ip: self.client_ip,
                your_ip: Ipv4Addr::UNSPECIFIED,
                server_ip: Ipv4Addr::UNSPECIFIED,
                router: None,
                subnet_mask: None,
                relay_agent_ip: Ipv4Addr::UNSPECIFIED,
                broadcast: false,
                requested_ip: self.requested_ip,
                client_identifier: None,
                server_identifier: self.server_identifier,
                parameter_request_list: None,
                dns_servers: None,
                max_size: None,
                lease_duration: None,
                renew_duration: None,
                rebind_duration: None,
                additional_options: &[],
            };
            let udp = UdpRepr {
                src_port: self.source_port,
                dst_port: DHCP_SERVER_PORT,
            };
            let ip = Ipv4Repr {
                src_addr: self.client_ip,
                dst_addr: self.destination,
                next_header: IpProtocol::Udp,
                payload_len: udp.header_len() + dhcp.buffer_len(),
                hop_limit: HOP_LIMIT,
            };
            let ethernet = EthernetRepr {
                src_addr: self.client,
                dst_addr: if self.destination == Ipv4Addr::BROADCAST {
                    EthernetAddress::BROADCAST
                } else {
                    EthernetAddress(SERVER_MAC)
                },
                ethertype: EthernetProtocol::Ipv4,
            };
            let mut bytes = vec![0; ethernet.buffer_len() + ip.buffer_len() + ip.payload_len];
            let mut frame = EthernetFrame::new_unchecked(&mut bytes[..]);
            ethernet.emit(&mut frame);
            let checksums = ChecksumCapabilities::default();
            let mut packet = Ipv4Packet::new_unchecked(frame.payload_mut());
            ip.emit(&mut packet, &checksums);
            let mut datagram = UdpPacket::new_unchecked(packet.payload_mut());
            udp.emit(
                &mut datagram,
                &IpAddress::Ipv4(ip.src_addr),
                &IpAddress::Ipv4(ip.dst_addr),
                dhcp.buffer_len(),
                |payload| {
                    dhcp.emit(&mut DhcpPacket::new_unchecked(payload))
                        .expect("room");
                },
                &checksums,
            );
            bytes
        }
    }

    /// A client message from `client`, as a broadcast frame.
    pub(crate) fn client_frame(
        client: EthernetAddress,
        message_type: DhcpMessageType,
        requested_ip: Option<Ipv4Addr>,
        server_identifier: Option<Ipv4Addr>,
    ) -> Vec<u8> {
        Message::new(client, message_type, requested_ip, server_identifier).frame()
    }

    /// A reply's addressing and contents.
    #[derive(Debug, PartialEq, Eq)]
    struct Reply {
        ethernet_destination: EthernetAddress,
        ip_destination: Ipv4Addr,
        message_type: DhcpMessageType,
        client_ip: Ipv4Addr,
        your_ip: Ipv4Addr,
        lease_duration: Option<u32>,
    }

    fn parse_reply(frame: &[u8]) -> Reply {
        let ethernet = EthernetFrame::new_checked(frame).expect("frame");
        let packet = Ipv4Packet::new_checked(ethernet.payload()).expect("ip");
        let ip = Ipv4Repr::parse(&packet, &ChecksumCapabilities::default()).expect("checksum");
        assert_eq!(ip.src_addr, LEASE.router);
        let datagram = UdpPacket::new_checked(packet.payload()).expect("udp");
        assert_eq!(datagram.dst_port(), DHCP_CLIENT_PORT);
        let message = DhcpPacket::new_checked(datagram.payload()).expect("dhcp");
        let reply = DhcpRepr::parse(&message).expect("dhcp");
        assert_eq!(reply.transaction_id, 0x1234_5678);
        assert_eq!(reply.server_identifier, Some(LEASE.router));
        Reply {
            ethernet_destination: ethernet.dst_addr(),
            ip_destination: ip.dst_addr,
            message_type: reply.message_type,
            client_ip: reply.client_ip,
            your_ip: reply.your_ip,
            lease_duration: reply.lease_duration,
        }
    }

    /// A broadcast reply with no `ciaddr`.
    fn broadcast(message_type: DhcpMessageType, your_ip: Ipv4Addr, lease: Option<u32>) -> Reply {
        Reply {
            ethernet_destination: EthernetAddress::BROADCAST,
            ip_destination: Ipv4Addr::BROADCAST,
            message_type,
            client_ip: Ipv4Addr::UNSPECIFIED,
            your_ip,
            lease_duration: lease,
        }
    }

    const LEASE_TIME: Duration = Duration::from_secs(86_400);
    const T0: Duration = Duration::from_secs(10);

    /// A server whose lease `CLIENT` took at [`T0`].
    fn bound() -> DhcpServer {
        let mut server = DhcpServer::new(LEASE, SERVER_MAC);
        let request = client_frame(
            CLIENT,
            DhcpMessageType::Request,
            Some(LEASE.address),
            Some(LEASE.router),
        );
        let handled = server.handle(&request, T0).expect("DHCP");
        assert!(handled.change.is_some());
        server
    }

    #[test]
    fn discover_request_release() {
        let mut server = DhcpServer::new(LEASE, SERVER_MAC);
        let handled = server
            .handle(
                &client_frame(CLIENT, DhcpMessageType::Discover, None, None),
                T0,
            )
            .expect("DHCP");
        assert_eq!(
            parse_reply(&handled.reply.expect("offer")),
            broadcast(DhcpMessageType::Offer, LEASE.address, Some(86_400))
        );
        assert_eq!(server.bound_address(), None);

        let request = client_frame(
            CLIENT,
            DhcpMessageType::Request,
            Some(LEASE.address),
            Some(LEASE.router),
        );
        let handled = server.handle(&request, T0).expect("DHCP");
        assert_eq!(
            parse_reply(&handled.reply.expect("ack")),
            broadcast(DhcpMessageType::Ack, LEASE.address, Some(86_400))
        );
        assert_eq!(
            handled.change,
            Some(LeaseChange::Bound {
                client: CLIENT.0,
                address: LEASE.address
            })
        );
        let again = server.handle(&request, T0).expect("DHCP");
        assert_eq!(again.change, None, "a repeated request changes nothing");

        let other = EthernetAddress([2, 0, 0, 0, 0, 9]);
        let handled = server
            .handle(
                &client_frame(other, DhcpMessageType::Discover, None, None),
                T0,
            )
            .expect("DHCP");
        assert!(handled.reply.is_none(), "one address, already leased");

        let handled = server
            .handle(
                &client_frame(CLIENT, DhcpMessageType::Release, None, Some(LEASE.router)),
                T0,
            )
            .expect("DHCP");
        assert_eq!(
            handled.change,
            Some(LeaseChange::Ended { client: CLIENT.0 })
        );
        assert_eq!(server.bound_address(), None);
    }

    #[test]
    fn a_renewal_is_unicast_and_extends_the_lease() {
        let mut server = bound();
        let renewed = T0 + LEASE_TIME / 2;
        let handled = server
            .handle(&Message::renewal().frame(), renewed)
            .expect("DHCP");
        assert_eq!(handled.change, None);
        assert_eq!(
            parse_reply(&handled.reply.expect("ack")),
            Reply {
                ethernet_destination: CLIENT,
                ip_destination: LEASE.address,
                message_type: DhcpMessageType::Ack,
                client_ip: LEASE.address,
                your_ip: LEASE.address,
                lease_duration: Some(86_400),
            }
        );
        assert_eq!(server.expire(T0 + LEASE_TIME), None, "renewed");
        assert_eq!(server.bound_address(), Some(LEASE.address));
        assert_eq!(
            server.expire(renewed + LEASE_TIME),
            Some(LeaseChange::Expired { client: CLIENT.0 })
        );
        assert_eq!(server.bound_address(), None);
    }

    #[test]
    fn a_lease_that_is_not_renewed_expires() {
        let mut server = bound();
        assert_eq!(
            server.expire(T0 + LEASE_TIME - Duration::from_millis(1)),
            None
        );
        assert_eq!(
            server.expire(T0 + LEASE_TIME),
            Some(LeaseChange::Expired { client: CLIENT.0 })
        );
        assert_eq!(server.bound_address(), None);
        assert_eq!(server.expire(T0 + LEASE_TIME * 2), None, "once");
        let other = EthernetAddress([2, 0, 0, 0, 0, 9]);
        let handled = server
            .handle(
                &client_frame(other, DhcpMessageType::Discover, None, None),
                T0,
            )
            .expect("DHCP");
        assert!(handled.reply.is_some(), "free for another client");
    }

    #[test]
    fn requests_for_other_addresses_or_servers() {
        let mut server = DhcpServer::new(LEASE, SERVER_MAC);
        let handled = server
            .handle(
                &client_frame(
                    CLIENT,
                    DhcpMessageType::Request,
                    Some(Ipv4Addr::new(192, 168, 0, 99)),
                    None,
                ),
                T0,
            )
            .expect("DHCP");
        assert_eq!(
            parse_reply(&handled.reply.expect("nak")),
            broadcast(DhcpMessageType::Nak, Ipv4Addr::UNSPECIFIED, None)
        );
        let handled = server
            .handle(
                &client_frame(
                    CLIENT,
                    DhcpMessageType::Request,
                    Some(LEASE.address),
                    Some(Ipv4Addr::new(192, 168, 0, 2)),
                ),
                T0,
            )
            .expect("DHCP");
        assert!(handled.reply.is_none(), "the client chose another server");
        assert_eq!(server.bound_address(), None);
    }

    #[test]
    fn other_frames_pass_through() {
        let mut server = DhcpServer::new(LEASE, SERVER_MAC);
        let mut frame = client_frame(CLIENT, DhcpMessageType::Discover, None, None);
        // UDP destination port 68 instead of 67.
        frame[37] = 68;
        assert!(server.handle(&frame, T0).is_none());
        let from_another_port = Message {
            source_port: 1068,
            ..Message::new(CLIENT, DhcpMessageType::Discover, None, None)
        };
        assert!(server.handle(&from_another_port.frame(), T0).is_none());
        let to_another_server = Message {
            destination: Ipv4Addr::new(192, 168, 0, 2),
            ..Message::renewal()
        };
        assert!(server.handle(&to_another_server.frame(), T0).is_none());
        let mut arp = vec![0xFF; 6];
        arp.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0x08, 0x06]);
        arp.resize(60, 0);
        assert!(server.handle(&arp, T0).is_none());
    }
}

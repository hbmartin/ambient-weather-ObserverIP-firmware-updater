//! UDP forwards: datagrams between host programs and the module's UDP ports.
//!
//! A forward binds a host address and relays each datagram that arrives there
//! into the virtual LAN, from the router to one module port: at the module's
//! leased address, or as a limited broadcast. The router sends each host
//! program's datagrams from a router port of its own, the program's own port
//! when no other program holds it, and remembers the pairing. Datagrams the
//! module sends to that router port, unicast or broadcast, go back to the host
//! program. They leave the host from the forward for the module port they came
//! from, as a port forward answers, or else from a host socket the relay opens
//! for that module port. A host program can answer to the address it heard
//! from, and the router passes that on to the same module port.

use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::udp;
use smoltcp::wire::{IpAddress, IpEndpoint};

use super::{Event, LOCAL_PORTS};
use crate::periph::mac::MAX_FRAME;

/// The longest UDP payload that fits one untagged Ethernet frame with an IPv4
/// header and no options. The router does not fragment.
const MAX_PAYLOAD: usize = MAX_FRAME - 14 - 20 - 8;
/// Datagrams each host socket hands the router per poll, so that a busy host
/// program still leaves the poll time for the rest.
const RECEIVE_BUDGET: usize = 32;
/// Datagrams and bytes each router port queues in each direction.
const QUEUED_DATAGRAMS: usize = 32;
const QUEUED_BYTES: usize = 32 * 1024;
/// How long a host program's router port lasts without a datagram either way,
/// on the station's clock.
const MAPPING_TIMEOUT: Duration = Duration::from_secs(120);

/// Where a forward delivers host datagrams on the virtual LAN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdpDestination {
    /// The module's leased address.
    Module,
    /// The limited broadcast address, 255.255.255.255, in a frame to every
    /// station.
    Broadcast,
}

/// A bound host address that relays to one module port.
#[derive(Debug)]
struct HostSocket {
    socket: UdpSocket,
    address: SocketAddr,
    module_port: u16,
    destination: UdpDestination,
    /// Whether the user asked for it, rather than the relay opening it to carry
    /// the module's datagrams from a port with no forward.
    forward: bool,
}

/// A host program and the router port its datagrams leave from.
#[derive(Debug)]
struct Mapping {
    /// Where the host program sends from.
    peer: SocketAddr,
    /// The host address it sent to, where the module's answers come from.
    via: IpAddr,
    router_port: u16,
    socket: SocketHandle,
    /// The last datagram either way, on the station's clock.
    last_used: Duration,
}

/// The UDP forwards of a virtual LAN and the router ports they use.
#[derive(Debug)]
pub(super) struct UdpRelay {
    /// The router's own address: module datagrams to any other address
    /// reached the router as broadcasts.
    router: Ipv4Addr,
    sockets: Vec<HostSocket>,
    mappings: Vec<Mapping>,
    /// Room for any datagram, so that a long one is seen as long, not cut.
    buffer: Vec<u8>,
}

impl UdpRelay {
    /// A relay for the router at `router`, with no forwards.
    pub(super) fn new(router: Ipv4Addr) -> Self {
        Self {
            router,
            sockets: Vec::new(),
            mappings: Vec::new(),
            buffer: vec![0; usize::from(u16::MAX)],
        }
    }

    /// Relays datagrams that arrive at `socket` to `module_port`.
    pub(super) fn forward(
        &mut self,
        socket: UdpSocket,
        module_port: u16,
        destination: UdpDestination,
    ) -> io::Result<()> {
        socket.set_nonblocking(true)?;
        if destination == UdpDestination::Broadcast {
            socket.set_broadcast(true)?;
        }
        let address = socket.local_addr()?;
        self.sockets.push(HostSocket {
            socket,
            address,
            module_port,
            destination,
            forward: true,
        });
        Ok(())
    }

    /// How many forwards the user asked for.
    pub(super) fn forwards(&self) -> usize {
        self.sockets.iter().filter(|host| host.forward).count()
    }

    /// Queues what host programs sent toward the module at `module`, its
    /// leased address, or drops it with an event when it has none.
    pub(super) fn relay_from_host(
        &mut self,
        sockets: &mut SocketSet<'static>,
        module: Option<Ipv4Addr>,
        now: Duration,
        events: &mut Vec<Event>,
    ) {
        for index in 0..self.sockets.len() {
            for _ in 0..RECEIVE_BUDGET {
                let host = &self.sockets[index];
                let (len, peer) = match host.socket.recv_from(&mut self.buffer) {
                    Ok(received) => received,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    // A reset or refusal left by an earlier send to a host
                    // program that has gone.
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::Interrupted
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => {
                        events.push(Event::UdpFailed {
                            address: host.address,
                            error: error.to_string(),
                        });
                        break;
                    }
                };
                let dropped = |reason| Event::DatagramDropped { peer, reason };
                let Some(module) = module else {
                    events.push(dropped("the module has no address yet"));
                    continue;
                };
                if len > MAX_PAYLOAD {
                    events.push(dropped("it does not fit one Ethernet frame"));
                    continue;
                }
                let (module_port, destination, via) =
                    (host.module_port, host.destination, host.address.ip());
                let Some(mapping) = self.mapping(sockets, peer, via) else {
                    events.push(dropped("the router has no free local port"));
                    continue;
                };
                mapping.last_used = now;
                let address = match destination {
                    UdpDestination::Module => module,
                    UdpDestination::Broadcast => Ipv4Addr::BROADCAST,
                };
                let remote = IpEndpoint::new(IpAddress::Ipv4(address), module_port);
                let router = sockets.get_mut::<udp::Socket>(mapping.socket);
                if router.send_slice(&self.buffer[..len], remote).is_err() {
                    events.push(dropped("the router's queue toward the module is full"));
                    continue;
                }
                events.push(Event::DatagramToModule {
                    peer,
                    port: module_port,
                    len,
                    broadcast: destination == UdpDestination::Broadcast,
                });
            }
        }
    }

    /// Sends the host programs what the module sent to their router ports,
    /// and frees router ports that went unused for [`MAPPING_TIMEOUT`].
    pub(super) fn relay_to_host(
        &mut self,
        sockets: &mut SocketSet<'static>,
        now: Duration,
        events: &mut Vec<Event>,
    ) {
        for index in 0..self.mappings.len() {
            loop {
                let mapping = &self.mappings[index];
                let router = sockets.get_mut::<udp::Socket>(mapping.socket);
                let Ok((len, meta)) = router.recv_slice(&mut self.buffer) else {
                    break;
                };
                let (peer, via) = (mapping.peer, mapping.via);
                self.mappings[index].last_used = now;
                let port = meta.endpoint.port;
                let broadcast = meta.local_address.is_some_and(|local| match local {
                    IpAddress::Ipv4(local) => local != self.router,
                });
                let Some(host) = self.host_socket(via, port, events) else {
                    continue;
                };
                let host = &self.sockets[host];
                match host.socket.send_to(&self.buffer[..len], peer) {
                    Ok(_) => events.push(Event::DatagramToHost {
                        port,
                        peer,
                        len,
                        broadcast,
                    }),
                    Err(error) => events.push(Event::UdpFailed {
                        address: host.address,
                        error: error.to_string(),
                    }),
                }
            }
        }
        self.mappings.retain(|mapping| {
            let live = now.saturating_sub(mapping.last_used) < MAPPING_TIMEOUT;
            if !live {
                sockets.remove(mapping.socket);
            }
            live
        });
    }

    /// The index of the host socket that carries the module's datagrams from `module_port`
    /// to programs that reached the host address `via`: the forward to that
    /// port, or a socket the relay opens at `via`, on the module's port when it
    /// is free.
    fn host_socket(
        &mut self,
        via: IpAddr,
        module_port: u16,
        events: &mut Vec<Event>,
    ) -> Option<usize> {
        let found = self
            .sockets
            .iter()
            .position(|host| host.address.ip() == via && host.module_port == module_port);
        if found.is_some() {
            return found;
        }
        let opened = UdpSocket::bind((via, module_port))
            .or_else(|_| UdpSocket::bind((via, 0)))
            .and_then(|socket| {
                socket.set_nonblocking(true)?;
                let address = socket.local_addr()?;
                Ok(HostSocket {
                    socket,
                    address,
                    module_port,
                    destination: UdpDestination::Module,
                    forward: false,
                })
            });
        match opened {
            Ok(host) => {
                self.sockets.push(host);
                Some(self.sockets.len() - 1)
            }
            Err(error) => {
                events.push(Event::UdpFailed {
                    address: SocketAddr::new(via, module_port),
                    error: error.to_string(),
                });
                None
            }
        }
    }

    /// The router port for `peer` reaching the host address `via`, opening
    /// one if it has none.
    fn mapping(
        &mut self,
        sockets: &mut SocketSet<'static>,
        peer: SocketAddr,
        via: IpAddr,
    ) -> Option<&mut Mapping> {
        if let Some(index) = self
            .mappings
            .iter()
            .position(|mapping| mapping.peer == peer && mapping.via == via)
        {
            return self.mappings.get_mut(index);
        }
        let in_use: BTreeSet<u16> = self
            .mappings
            .iter()
            .map(|mapping| mapping.router_port)
            .collect();
        let router_port = std::iter::once(peer.port())
            .chain(LOCAL_PORTS)
            .find(|port| *port != 0 && !in_use.contains(port))?;
        let buffer = || {
            udp::PacketBuffer::new(
                vec![udp::PacketMetadata::EMPTY; QUEUED_DATAGRAMS],
                vec![0; QUEUED_BYTES],
            )
        };
        let mut socket = udp::Socket::new(buffer(), buffer());
        socket.bind(router_port).ok()?;
        let socket = sockets.add(socket);
        self.mappings.push(Mapping {
            peer,
            via,
            router_port,
            socket,
            last_used: Duration::ZERO,
        });
        self.mappings.last_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(text: &str) -> SocketAddr {
        text.parse().expect("address")
    }

    #[test]
    fn a_program_keeps_its_own_port_unless_another_holds_it() {
        let mut relay = UdpRelay::new(Ipv4Addr::new(192, 0, 2, 254));
        let mut sockets = SocketSet::new(Vec::new());
        let via = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let mut port_for = |text: &str| {
            relay
                .mapping(&mut sockets, peer(text), via)
                .expect("a free port")
                .router_port
        };
        assert_eq!(port_for("192.0.2.1:25120"), 25_120);
        assert_eq!(port_for("192.0.2.1:25120"), 25_120, "the same program");
        assert_eq!(port_for("192.0.2.2:25120"), *LOCAL_PORTS.start());
        assert_eq!(port_for("192.0.2.3:25120"), *LOCAL_PORTS.start() + 1);
    }

    #[test]
    fn a_router_port_unused_for_the_timeout_is_freed() {
        let mut relay = UdpRelay::new(Ipv4Addr::new(192, 0, 2, 254));
        let mut sockets = SocketSet::new(Vec::new());
        let via = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let mapping = relay
            .mapping(&mut sockets, peer("192.0.2.1:25120"), via)
            .expect("a free port");
        mapping.last_used = Duration::from_secs(5);
        let mut events = Vec::new();
        relay.relay_to_host(
            &mut sockets,
            Duration::from_secs(5) + MAPPING_TIMEOUT / 2,
            &mut events,
        );
        assert_eq!(relay.mappings.len(), 1);
        relay.relay_to_host(
            &mut sockets,
            Duration::from_secs(5) + MAPPING_TIMEOUT,
            &mut events,
        );
        assert!(relay.mappings.is_empty());
        assert_eq!(sockets.iter().count(), 0, "the router socket is removed");
        assert!(events.is_empty());
    }
}

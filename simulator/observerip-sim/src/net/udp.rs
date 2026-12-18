//! UDP forwards: datagrams between host programs and the module's UDP ports.
//!
//! A forward binds a host address and relays each datagram that arrives there
//! into the virtual LAN, from the router to one module port: at the module's
//! leased address, or as a limited broadcast. The router sends a host
//! program's datagrams to each forward from a router port of its own for that
//! program and forward, the program's own port when no other mapping holds
//! it, and remembers the pairing. Datagrams the module sends to that router
//! port, unicast or broadcast, go back to the host program. They leave the
//! host from the forward the program sent to, when they come from that
//! forward's module port, as a port forward answers. Otherwise they leave
//! from a socket the relay opens at that address for the module port they
//! came from, on that port when nothing else holds it, and closes once it
//! goes unused. A forward the user asked for never carries another forward's
//! answers, so a program's datagrams to it always get a router port of their
//! own, whichever it sent to first. A socket another exchange of the same
//! program already uses is never shared, so the relay opens another. A host
//! program can answer to the address it heard from, and the router passes
//! that on to the same module port from the same router port.
//!
//! A forward needs a specific host address, not a wildcard one, because the
//! module's answers leave from the address the program reached.

use std::collections::BTreeSet;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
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
/// How long a host program's router port, or a host socket the relay opened,
/// lasts without a datagram either way, on the station's clock.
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
    /// Whether the user asked for it. Otherwise the relay opened it to carry
    /// the module's datagrams to a program from another port than the one the
    /// program's forward relays to, even when a forward relays to that port: a
    /// forward the user asked for carries answers only to the programs that
    /// sent to it. The relay closes a socket it opened after
    /// [`MAPPING_TIMEOUT`] unused.
    forward: bool,
    /// The last datagram either way, on the station's clock.
    last_used: Duration,
}

/// A host program and the router port its datagrams leave from.
#[derive(Debug)]
struct Mapping {
    /// Where the host program sends from.
    peer: SocketAddr,
    /// The forward it sent to, where the module's answers leave the host.
    via: SocketAddr,
    /// The other host sockets the module's datagrams for this mapping left
    /// from, because they came from a port `via` does not relay to. What the
    /// program sends to one of them leaves from this mapping's router port too.
    alternates: Vec<SocketAddr>,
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
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] when `socket` is bound to a
    /// wildcard address or `module_port` is 0, and otherwise the error from
    /// setting up the socket.
    pub(super) fn forward(
        &mut self,
        socket: UdpSocket,
        module_port: u16,
        destination: UdpDestination,
    ) -> io::Result<()> {
        let address = socket.local_addr()?;
        if address.ip().is_unspecified() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "a UDP forward needs a specific host address, not {address}: \
                     the module's answers leave from the address a program reached"
                ),
            ));
        }
        if module_port == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a UDP forward needs a module port other than 0",
            ));
        }
        socket.set_nonblocking(true)?;
        if destination == UdpDestination::Broadcast {
            socket.set_broadcast(true)?;
        }
        self.sockets.push(HostSocket {
            socket,
            address,
            module_port,
            destination,
            forward: true,
            last_used: Duration::ZERO,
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
                let host = &mut self.sockets[index];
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
                host.last_used = now;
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
                    (host.module_port, host.destination, host.address);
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
    /// and frees router ports and the host sockets the relay opened that went
    /// unused for [`MAPPING_TIMEOUT`].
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
                let peer = mapping.peer;
                self.mappings[index].last_used = now;
                let port = meta.endpoint.port;
                let broadcast = meta.local_address.is_some_and(|local| match local {
                    IpAddress::Ipv4(local) => local != self.router,
                });
                let Some(host) = self.host_socket(index, port, now, events) else {
                    continue;
                };
                let host = &mut self.sockets[host];
                host.last_used = now;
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
        let mut closed = Vec::new();
        self.sockets.retain(|host| {
            let live = host.forward || now.saturating_sub(host.last_used) < MAPPING_TIMEOUT;
            if !live {
                closed.push(host.address);
            }
            live
        });
        for mapping in &mut self.mappings {
            mapping
                .alternates
                .retain(|address| !closed.contains(address));
        }
    }

    /// The index of the host socket that carries the module's datagrams from
    /// `module_port` to the program of mapping `index`. That is the forward it
    /// sent to when that relays to the port, then a socket the mapping already
    /// uses for the port. Otherwise it is a socket the relay opened at the
    /// forward's address for the port that no other mapping of the same
    /// program uses, or else one the relay opens there, on the module's port
    /// when that is free. A forward the user asked for is never one: a
    /// datagram to it must reach its own mapping. The mapping keeps the socket
    /// as an alternate.
    fn host_socket(
        &mut self,
        index: usize,
        module_port: u16,
        now: Duration,
        events: &mut Vec<Event>,
    ) -> Option<usize> {
        let mapping = &self.mappings[index];
        let (peer, via) = (mapping.peer, mapping.via);
        let serves = |host: &HostSocket| host.module_port == module_port;
        let own = self.sockets.iter().position(|host| {
            serves(host) && (host.address == via || mapping.alternates.contains(&host.address))
        });
        if own.is_some() {
            return own;
        }
        let taken = |address: SocketAddr| {
            self.mappings.iter().any(|other| {
                other.peer == peer && (other.via == address || other.alternates.contains(&address))
            })
        };
        let free = |host: &HostSocket| {
            !host.forward && same_host(host.address, via) && serves(host) && !taken(host.address)
        };
        let found = self
            .sockets
            .iter()
            .position(free)
            .or_else(|| self.open(via, module_port, now, events))?;
        self.mappings[index]
            .alternates
            .push(self.sockets[found].address);
        Some(found)
    }

    /// Opens a host socket at `via`'s address that carries the module's
    /// datagrams from `module_port`, on that port when it is free, and
    /// returns its index.
    fn open(
        &mut self,
        via: SocketAddr,
        module_port: u16,
        now: Duration,
        events: &mut Vec<Event>,
    ) -> Option<usize> {
        let opened = UdpSocket::bind(on_port(via, module_port))
            .or_else(|_| UdpSocket::bind(on_port(via, 0)))
            .and_then(|socket| {
                socket.set_nonblocking(true)?;
                let address = socket.local_addr()?;
                Ok(HostSocket {
                    socket,
                    address,
                    module_port,
                    destination: UdpDestination::Module,
                    forward: false,
                    last_used: now,
                })
            });
        match opened {
            Ok(host) => {
                self.sockets.push(host);
                Some(self.sockets.len() - 1)
            }
            Err(error) => {
                events.push(Event::UdpFailed {
                    address: on_port(via, module_port),
                    error: error.to_string(),
                });
                None
            }
        }
    }

    /// The router port for `peer` reaching the host socket `via`, either the
    /// forward of a mapping or one of its alternates, opening one if it has
    /// none.
    fn mapping(
        &mut self,
        sockets: &mut SocketSet<'static>,
        peer: SocketAddr,
        via: SocketAddr,
    ) -> Option<&mut Mapping> {
        if let Some(index) = self.mappings.iter().position(|mapping| {
            mapping.peer == peer && (mapping.via == via || mapping.alternates.contains(&via))
        }) {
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
            alternates: Vec::new(),
            router_port,
            socket,
            last_used: Duration::ZERO,
        });
        self.mappings.last_mut()
    }
}

/// `address` on `port`. An IPv6 address keeps its interface scope and flow
/// label, without which a link-local address cannot be bound.
fn on_port(address: SocketAddr, port: u16) -> SocketAddr {
    let mut address = address;
    address.set_port(port);
    address
}

/// Whether `a` and `b` are on the same host address, whatever their ports:
/// the same IP and, for IPv6, the same interface scope, since one link-local
/// address can be on several interfaces.
fn same_host(a: SocketAddr, b: SocketAddr) -> bool {
    match (a, b) {
        (SocketAddr::V6(a), SocketAddr::V6(b)) => a.ip() == b.ip() && a.scope_id() == b.scope_id(),
        _ => a.ip() == b.ip(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddrV6;

    fn peer(text: &str) -> SocketAddr {
        text.parse().expect("address")
    }

    #[test]
    fn a_program_keeps_its_own_port_unless_another_holds_it() {
        let mut relay = UdpRelay::new(Ipv4Addr::new(192, 0, 2, 254));
        let mut sockets = SocketSet::new(Vec::new());
        let via = peer("127.0.0.1:5000");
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
    fn a_program_gets_a_router_port_for_each_forward_it_sends_to() {
        let mut relay = UdpRelay::new(Ipv4Addr::new(192, 0, 2, 254));
        let mut sockets = SocketSet::new(Vec::new());
        let program = peer("192.0.2.1:25120");
        let first = relay
            .mapping(&mut sockets, program, peer("127.0.0.1:5000"))
            .expect("a free port")
            .router_port;
        let second = relay
            .mapping(&mut sockets, program, peer("127.0.0.1:5001"))
            .expect("a free port")
            .router_port;
        assert_eq!(first, 25_120);
        assert_eq!(second, *LOCAL_PORTS.start());
    }

    #[test]
    fn an_address_keeps_its_interface_scope_on_another_port() {
        let link_local = "fe80::1".parse().expect("address");
        let scoped = SocketAddr::V6(SocketAddrV6::new(link_local, 5_000, 7, 3));
        let SocketAddr::V6(moved) = on_port(scoped, 25_124) else {
            panic!("still IPv6");
        };
        assert_eq!(
            (moved.port(), moved.scope_id(), moved.flowinfo()),
            (25_124, 3, 7)
        );
        assert!(same_host(scoped, on_port(scoped, 0)));
        let other_interface = SocketAddr::V6(SocketAddrV6::new(link_local, 5_000, 7, 4));
        assert!(!same_host(scoped, other_interface));
        assert!(same_host(peer("127.0.0.1:1"), peer("127.0.0.1:2")));
        assert!(!same_host(peer("127.0.0.1:1"), peer("127.0.0.2:1")));
        assert!(!same_host(peer("127.0.0.1:1"), peer("[::1]:1")));
    }

    /// The interface scope of `fe80::1` on `lo0`, which macOS gives every
    /// host.
    #[cfg(target_os = "macos")]
    fn loopback_link_local_scope() -> u32 {
        let output = std::process::Command::new("ifconfig")
            .arg("lo0")
            .output()
            .expect("running ifconfig");
        let listing = String::from_utf8_lossy(&output.stdout);
        listing
            .lines()
            .filter_map(|line| line.trim().strip_prefix("inet6 fe80::1%lo0 "))
            .find_map(|rest| {
                let mut words = rest.split_whitespace();
                words.find(|word| *word == "scopeid")?;
                u32::from_str_radix(words.next()?.strip_prefix("0x")?, 16).ok()
            })
            .unwrap_or_else(|| panic!("lo0 has no fe80::1: {listing}"))
    }

    /// A socket the relay opens beside a forward on a link-local address is
    /// bound on the forward's interface, and another program reuses it: an
    /// address without its scope cannot be bound, and matches no socket.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_alternate_beside_a_link_local_forward_keeps_its_interface() {
        let scope = loopback_link_local_scope();
        let link_local = "fe80::1".parse().expect("address");
        let forward = UdpSocket::bind(SocketAddrV6::new(link_local, 0, 0, scope))
            .expect("binding fe80::1 on lo0");
        let via = forward.local_addr().expect("address");
        let mut relay = UdpRelay::new(Ipv4Addr::new(192, 0, 2, 254));
        let mut sockets = SocketSet::new(Vec::new());
        relay
            .forward(forward, 25_122, UdpDestination::Module)
            .expect("forward");
        let mut events = Vec::new();
        let program = |port| SocketAddr::V6(SocketAddrV6::new(link_local, port, 0, scope));
        relay
            .mapping(&mut sockets, program(25_120), via)
            .expect("a free port");
        let opened = relay
            .host_socket(0, 25_124, Duration::ZERO, &mut events)
            .expect("opened");
        assert!(events.is_empty(), "{events:?}");
        let SocketAddr::V6(alternate) = relay.sockets[opened].address else {
            panic!("an IPv6 alternate");
        };
        assert_eq!((*alternate.ip(), alternate.scope_id()), (link_local, scope));
        relay
            .mapping(&mut sockets, program(25_121), via)
            .expect("a free port");
        assert_eq!(
            relay.host_socket(1, 25_124, Duration::ZERO, &mut events),
            Some(opened),
            "another program's exchange reuses it"
        );
        assert_eq!(relay.sockets.len(), 2);
    }

    #[test]
    fn a_wildcard_address_or_module_port_0_cannot_be_forwarded() {
        let mut relay = UdpRelay::new(Ipv4Addr::new(192, 0, 2, 254));
        for (address, module_port) in [("0.0.0.0:0", 25_122), ("127.0.0.1:0", 0)] {
            let socket = UdpSocket::bind(address).expect("bind");
            let error = relay
                .forward(socket, module_port, UdpDestination::Module)
                .expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{address}");
        }
        assert_eq!(relay.forwards(), 0);
    }

    #[test]
    fn a_socket_the_relay_opened_closes_after_the_timeout_but_a_forward_stays() {
        let mut relay = UdpRelay::new(Ipv4Addr::new(192, 0, 2, 254));
        let mut sockets = SocketSet::new(Vec::new());
        let forward = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let via = forward.local_addr().expect("address");
        relay
            .forward(forward, 25_122, UdpDestination::Module)
            .expect("forward");
        let mut events = Vec::new();
        let start = Duration::from_secs(5);
        relay
            .mapping(&mut sockets, peer("192.0.2.1:25120"), via)
            .expect("a free port")
            .last_used = start + MAPPING_TIMEOUT;
        let opened = relay
            .host_socket(0, 25_124, start, &mut events)
            .expect("opened");
        assert!(!relay.sockets[opened].forward);
        assert_eq!(relay.sockets.len(), 2);
        let alternate = relay.sockets[opened].address;
        assert_eq!(relay.mappings[0].alternates, [alternate]);

        relay.relay_to_host(&mut sockets, start + MAPPING_TIMEOUT / 2, &mut events);
        assert_eq!(relay.sockets.len(), 2);
        relay.relay_to_host(&mut sockets, start + MAPPING_TIMEOUT, &mut events);
        assert_eq!(relay.sockets.len(), 1);
        assert_eq!(relay.forwards(), 1, "the forward stays");
        assert!(
            relay.mappings[0].alternates.is_empty(),
            "the closed socket is no longer an alternate"
        );
        assert!(events.is_empty(), "{events:?}");
    }

    /// An alternate is a socket the relay opened, never a forward the user
    /// asked for, even one for the answering port, and two mappings of one
    /// program never share one. Other programs may.
    #[test]
    fn alternates_are_relay_opened_never_a_forward_and_never_shared_by_one_program() {
        let mut relay = UdpRelay::new(Ipv4Addr::new(192, 0, 2, 254));
        let mut sockets = SocketSet::new(Vec::new());
        let bind = || UdpSocket::bind("127.0.0.1:0").expect("bind");
        let (first, second) = (bind(), bind());
        let (first, second) = (
            first.local_addr().expect("address"),
            second.local_addr().expect("address"),
        );
        let mut events = Vec::new();
        let program = peer("192.0.2.1:25120");
        relay.mapping(&mut sockets, program, first).expect("first");
        relay
            .mapping(&mut sockets, program, second)
            .expect("second");
        // A forward for port 25124, before the socket the relay opened for it.
        let forward = bind();
        let forward_address = forward.local_addr().expect("address");
        relay
            .forward(forward, 25_124, UdpDestination::Module)
            .expect("forward");
        let opened = relay.open(first, 25_124, Duration::ZERO, &mut events);
        let opened = relay.sockets[opened.expect("opened")].address;

        let chosen = relay
            .host_socket(0, 25_124, Duration::ZERO, &mut events)
            .expect("a socket");
        assert_eq!(relay.sockets[chosen].address, opened);
        let chosen = relay
            .host_socket(1, 25_124, Duration::ZERO, &mut events)
            .expect("a socket");
        let another = relay.sockets[chosen].address;
        assert!(!relay.sockets[chosen].forward);
        assert_ne!(another, opened, "not shared by one program");
        assert_ne!(another, forward_address);
        let chosen = relay
            .host_socket(0, 25_124, Duration::ZERO, &mut events)
            .expect("a socket");
        assert_eq!(relay.sockets[chosen].address, opened, "kept");

        // Another program may use the same sockets, but not the forward.
        relay
            .mapping(&mut sockets, peer("192.0.2.2:25120"), first)
            .expect("other");
        let chosen = relay
            .host_socket(2, 25_124, Duration::ZERO, &mut events)
            .expect("a socket");
        assert_eq!(relay.sockets[chosen].address, opened);
        assert!(
            relay
                .mappings
                .iter()
                .all(|mapping| !mapping.alternates.contains(&forward_address)),
            "{:?}",
            relay.mappings
        );
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn a_router_port_unused_for_the_timeout_is_freed() {
        let mut relay = UdpRelay::new(Ipv4Addr::new(192, 0, 2, 254));
        let mut sockets = SocketSet::new(Vec::new());
        let via = peer("127.0.0.1:5000");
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

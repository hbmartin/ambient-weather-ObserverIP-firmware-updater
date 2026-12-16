//! The virtual LAN that connects a simulated module to programs on the host.
//!
//! The LAN is a two-port switch. One port is the module's Ethernet MAC. On the
//! other is the virtual router, built from smoltcp, which answers ARP and ping,
//! leases the module an address over DHCP ([`dhcp`]), and relays port forwards:
//! TCP ports on the host to ports on the module. The router has no uplink: frames
//! for other addresses go nowhere, so the firmware's uploads and DNS lookups never
//! leave the host.

pub mod dhcp;

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, DeviceCapabilities, Medium};
use smoltcp::socket::tcp;
use smoltcp::time::{Duration as NetDuration, Instant};
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr};

use crate::board::Board;
use crate::periph::mac::{Delivery, MAX_FRAME, MIN_FRAME};
use dhcp::{DhcpServer, Lease, LeaseChange};

/// The router's hardware address: locally administered, so it cannot clash with
/// a vendor-assigned one.
pub const ROUTER_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];

/// The address plan the LAN uses unless told otherwise. The router is the 4.6.2
/// image's default gateway.
pub const DEFAULT_LEASE: Lease = Lease {
    address: Ipv4Addr::new(192, 168, 0, 100),
    subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
    router: Ipv4Addr::new(192, 168, 0, 1),
    seconds: 24 * 60 * 60,
};

/// The bytes each forwarded connection buffers in each direction.
const SOCKET_BUFFER: usize = 16 * 1024;
/// Ports the router connects from.
const LOCAL_PORTS: std::ops::RangeInclusive<u16> = 49_152..=65_535;
/// How long a connection may go without acknowledgment before it is aborted.
const CONNECTION_TIMEOUT: NetDuration = NetDuration::from_secs(30);
/// Seed for the router's TCP initial sequence numbers.
const RANDOM_SEED: u64 = 0x4F42_5345_5256_4552;

/// The side of the LAN where the simulated module is.
pub trait Station {
    /// Removes and returns the frames the station sent since the last call.
    fn take_transmitted_frames(&mut self) -> Vec<Vec<u8>>;
    /// Offers the station a frame.
    fn receive_frame(&mut self, frame: &[u8]) -> Delivery;
}

impl Station for Board {
    fn take_transmitted_frames(&mut self) -> Vec<Vec<u8>> {
        Board::take_transmitted_frames(self)
    }

    fn receive_frame(&mut self, frame: &[u8]) -> Delivery {
        Board::receive_frame(self, frame)
    }
}

/// Something that happened on the LAN worth telling the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The module took the lease.
    Leased {
        /// The module's hardware address.
        client: [u8; 6],
        /// The leased address.
        address: Ipv4Addr,
    },
    /// The module released or declined the lease.
    LeaseEnded {
        /// The module's hardware address.
        client: [u8; 6],
    },
    /// A host program connected to a forwarded port.
    Connected {
        /// The host program's address.
        peer: SocketAddr,
        /// The module port it was forwarded to.
        port: u16,
    },
    /// A forwarded connection ended.
    Closed {
        /// The host program's address.
        peer: SocketAddr,
        /// How long it lasted on the station's clock.
        lasted: Duration,
    },
    /// A host program's connection could not be forwarded.
    Refused {
        /// The host program's address.
        peer: SocketAddr,
        /// Why.
        reason: &'static str,
    },
    /// Accepting connections on a forwarded port failed.
    AcceptFailed {
        /// The forwarded host address.
        address: SocketAddr,
        /// The operating system's error.
        error: String,
    },
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Leased { client, address } => {
                write!(f, "leased {address} to {}", EthernetAddress(*client))
            }
            Self::LeaseEnded { client } => {
                write!(f, "{} gave up its lease", EthernetAddress(*client))
            }
            Self::Connected { peer, port } => {
                write!(f, "connection from {peer} to module port {port}")
            }
            Self::Closed { peer, lasted } => write!(
                f,
                "connection from {peer} closed after {} ms of simulated time",
                lasted.as_millis()
            ),
            Self::Refused { peer, reason } => {
                write!(f, "refused connection from {peer}: {reason}")
            }
            Self::AcceptFailed { address, error } => {
                write!(f, "accepting on {address}: {error}")
            }
        }
    }
}

/// The LAN's wire, as the router's smoltcp device sees it.
#[derive(Debug, Default)]
struct Wire {
    /// Frames from the station, for the router.
    inbound: VecDeque<Vec<u8>>,
    /// Frames for the station.
    outbound: VecDeque<Vec<u8>>,
}

struct RxToken(Vec<u8>);

impl phy::RxToken for RxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

struct TxToken<'a>(&'a mut VecDeque<Vec<u8>>);

impl phy::TxToken for TxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        self.0.push_back(frame);
        result
    }
}

impl phy::Device for Wire {
    type RxToken<'a> = RxToken;
    type TxToken<'a> = TxToken<'a>;

    fn receive(&mut self, _: Instant) -> Option<(RxToken, TxToken<'_>)> {
        let frame = self.inbound.pop_front()?;
        Some((RxToken(frame), TxToken(&mut self.outbound)))
    }

    fn transmit(&mut self, _: Instant) -> Option<TxToken<'_>> {
        Some(TxToken(&mut self.outbound))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ethernet;
        capabilities.max_transmission_unit = MAX_FRAME;
        capabilities
    }
}

/// A host port forwarded to a module port.
struct Forward {
    listener: TcpListener,
    address: SocketAddr,
    module_port: u16,
}

/// A host program's connection, relayed through a router socket.
struct Connection {
    peer: SocketAddr,
    /// The host side, until the relay closes it.
    stream: Option<TcpStream>,
    socket: SocketHandle,
    /// Bytes from the host that the router socket has not taken yet.
    upstream: Vec<u8>,
    /// Bytes from the module that the host has not taken yet.
    downstream: Vec<u8>,
    /// The host stopped sending.
    host_finished: bool,
    /// The module ever accepted the connection.
    established: bool,
    /// When the router opened it, on the station's clock.
    opened: Duration,
}

/// The virtual LAN: the router, its DHCP server and the forwarded ports.
pub struct VirtualLan {
    dhcp: DhcpServer,
    wire: Wire,
    interface: Interface,
    sockets: SocketSet<'static>,
    forwards: Vec<Forward>,
    connections: Vec<Connection>,
    next_port: u16,
    events: Vec<Event>,
    /// The station's clock at the last poll.
    now: Duration,
}

impl fmt::Debug for VirtualLan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VirtualLan")
            .field("dhcp", &self.dhcp)
            .field("forwards", &self.forwards.len())
            .field("connections", &self.connections.len())
            .finish_non_exhaustive()
    }
}

impl VirtualLan {
    /// A LAN whose router has address `lease.router` and leases `lease`.
    ///
    /// # Panics
    ///
    /// Panics if `lease.subnet_mask` is not a contiguous mask.
    #[must_use]
    pub fn new(lease: Lease) -> Self {
        let mask = u32::from(lease.subnet_mask);
        let prefix = u8::try_from(mask.leading_ones()).expect("at most 32");
        assert_eq!(
            mask.checked_shl(u32::from(prefix)).unwrap_or(0),
            0,
            "{} is not a subnet mask",
            lease.subnet_mask
        );
        let mut wire = Wire::default();
        let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(ROUTER_MAC)));
        config.random_seed = RANDOM_SEED;
        let mut interface = Interface::new(config, &mut wire, Instant::ZERO);
        interface.update_ip_addrs(|addresses| {
            addresses
                .push(IpCidr::new(IpAddress::Ipv4(lease.router), prefix))
                .expect("room for one address");
        });
        Self {
            dhcp: DhcpServer::new(lease, ROUTER_MAC),
            wire,
            interface,
            sockets: SocketSet::new(Vec::new()),
            forwards: Vec::new(),
            connections: Vec::new(),
            next_port: *LOCAL_PORTS.start(),
            events: Vec::new(),
            now: Duration::ZERO,
        }
    }

    /// Forwards connections that `listener` accepts to `module_port` on the
    /// module's leased address.
    ///
    /// # Errors
    ///
    /// Returns the error from making the listener non-blocking.
    pub fn forward(&mut self, listener: TcpListener, module_port: u16) -> io::Result<()> {
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        self.forwards.push(Forward {
            listener,
            address,
            module_port,
        });
        Ok(())
    }

    /// The address the module holds a lease on, if any.
    #[must_use]
    pub fn leased_address(&self) -> Option<Ipv4Addr> {
        self.dhcp.bound_address()
    }

    /// Removes and returns what happened since the last call.
    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// Moves frames between `station` and the router, and bytes between the
    /// router and the host programs, at time `now` on the station's clock.
    pub fn poll(&mut self, now: Duration, station: &mut impl Station) {
        self.now = now;
        let micros = i64::try_from(now.as_micros()).unwrap_or(i64::MAX);
        let timestamp = Instant::from_micros(micros);
        for frame in station.take_transmitted_frames() {
            let Some(handled) = self.dhcp.handle(&frame) else {
                self.wire.inbound.push_back(frame);
                continue;
            };
            self.wire.outbound.extend(handled.reply);
            match handled.change {
                Some(LeaseChange::Bound { client, address }) => {
                    self.events.push(Event::Leased { client, address });
                }
                Some(LeaseChange::Ended { client }) => {
                    self.events.push(Event::LeaseEnded { client });
                }
                None => {}
            }
        }
        self.accept();
        self.relay();
        self.interface
            .poll(timestamp, &mut self.wire, &mut self.sockets);
        // Send what the relay queued and what the router's ingress let in.
        self.relay();
        self.interface
            .poll(timestamp, &mut self.wire, &mut self.sockets);
        self.deliver(station);
    }

    /// Offers queued frames to `station` until it pauses the wire.
    fn deliver(&mut self, station: &mut impl Station) {
        while let Some(frame) = self.wire.outbound.front_mut() {
            if frame.len() < MIN_FRAME {
                frame.resize(MIN_FRAME, 0);
            }
            if station.receive_frame(frame) == Delivery::Paused {
                break;
            }
            self.wire.outbound.pop_front();
        }
    }

    /// Accepts new host connections on the forwarded ports.
    fn accept(&mut self) {
        for index in 0..self.forwards.len() {
            loop {
                let forward = &self.forwards[index];
                let module_port = forward.module_port;
                match forward.listener.accept() {
                    Ok((stream, peer)) => self.open(stream, peer, module_port),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => {
                        self.events.push(Event::AcceptFailed {
                            address: forward.address,
                            error: error.to_string(),
                        });
                        break;
                    }
                }
            }
        }
    }

    /// Starts relaying a host connection to `module_port`.
    fn open(&mut self, stream: TcpStream, peer: SocketAddr, module_port: u16) {
        let Some(address) = self.dhcp.bound_address() else {
            self.events.push(Event::Refused {
                peer,
                reason: "the module has no address yet",
            });
            return;
        };
        if stream.set_nonblocking(true).is_err() {
            self.events.push(Event::Refused {
                peer,
                reason: "the host connection cannot be made non-blocking",
            });
            return;
        }
        let _ = stream.set_nodelay(true);
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; SOCKET_BUFFER]),
            tcp::SocketBuffer::new(vec![0; SOCKET_BUFFER]),
        );
        socket.set_timeout(Some(CONNECTION_TIMEOUT));
        let local_port = self.local_port();
        let remote = (IpAddress::Ipv4(address), module_port);
        if socket
            .connect(self.interface.context(), remote, local_port)
            .is_err()
        {
            self.events.push(Event::Refused {
                peer,
                reason: "the router cannot open a connection",
            });
            return;
        }
        let socket = self.sockets.add(socket);
        self.connections.push(Connection {
            peer,
            stream: Some(stream),
            socket,
            upstream: Vec::new(),
            downstream: Vec::new(),
            host_finished: false,
            established: false,
            opened: self.now,
        });
        self.events.push(Event::Connected {
            peer,
            port: module_port,
        });
    }

    /// The next local port that no open connection uses.
    fn local_port(&mut self) -> u16 {
        loop {
            let port = self.next_port;
            self.next_port = if port == *LOCAL_PORTS.end() {
                *LOCAL_PORTS.start()
            } else {
                port + 1
            };
            let in_use = self.connections.iter().any(|connection| {
                self.sockets
                    .get::<tcp::Socket>(connection.socket)
                    .local_endpoint()
                    .is_some_and(|endpoint| endpoint.port == port)
            });
            if !in_use {
                return port;
            }
        }
    }

    /// Moves bytes between each host connection and its router socket, and
    /// retires connections that both sides have finished.
    fn relay(&mut self) {
        let mut index = 0;
        while index < self.connections.len() {
            let connection = &mut self.connections[index];
            let socket = self.sockets.get_mut::<tcp::Socket>(connection.socket);
            connection.relay(socket);
            let state = socket.state();
            if connection.stream.is_none()
                && matches!(state, tcp::State::Closed | tcp::State::TimeWait)
            {
                let connection = self.connections.swap_remove(index);
                self.sockets.remove(connection.socket);
                self.events.push(if connection.established {
                    Event::Closed {
                        peer: connection.peer,
                        lasted: self.now.saturating_sub(connection.opened),
                    }
                } else {
                    Event::Refused {
                        peer: connection.peer,
                        reason: "the module did not accept the connection",
                    }
                });
            } else {
                index += 1;
            }
        }
    }
}

impl Connection {
    fn relay(&mut self, socket: &mut tcp::Socket<'_>) {
        if socket.state() == tcp::State::Established {
            self.established = true;
        }
        self.read_host(socket);
        if !self.upstream.is_empty()
            && socket.can_send()
            && let Ok(sent) = socket.send_slice(&self.upstream)
        {
            self.upstream.drain(..sent);
        }
        if self.host_finished && self.upstream.is_empty() {
            socket.close();
        }
        while socket.can_recv() && self.downstream.len() < SOCKET_BUFFER {
            let mut chunk = [0; 4096];
            match socket.recv_slice(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(received) => self.downstream.extend_from_slice(&chunk[..received]),
            }
        }
        self.write_host(socket);
        // The module finished sending, or the connection failed: once the host
        // has every byte, close the host side.
        let module_finished = matches!(
            socket.state(),
            tcp::State::CloseWait
                | tcp::State::LastAck
                | tcp::State::Closing
                | tcp::State::TimeWait
                | tcp::State::Closed
        );
        if module_finished && self.downstream.is_empty() && !socket.can_recv() {
            if let Some(stream) = self.stream.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
            socket.close();
        }
    }

    fn read_host(&mut self, socket: &mut tcp::Socket<'_>) {
        let Some(stream) = &mut self.stream else {
            return;
        };
        while !self.host_finished && self.upstream.len() < SOCKET_BUFFER {
            let mut chunk = [0; 4096];
            match stream.read(&mut chunk) {
                Ok(0) => self.host_finished = true,
                Ok(read) => self.upstream.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.stream = None;
                    socket.abort();
                    return;
                }
            }
        }
    }

    fn write_host(&mut self, socket: &mut tcp::Socket<'_>) {
        let Some(stream) = &mut self.stream else {
            self.downstream.clear();
            return;
        };
        while !self.downstream.is_empty() {
            match stream.write(&self.downstream) {
                Ok(0) => break,
                Ok(written) => {
                    self.downstream.drain(..written);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    self.stream = None;
                    self.downstream.clear();
                    socket.abort();
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smoltcp::socket::dhcpv4;

    const MODULE_MAC: [u8; 6] = [0; 6];
    const RESPONSE: &[u8] = b"HTTP/1.0 200 OK\r\n\r\n<title>LiveData</title>";

    /// A stand-in module: a smoltcp stack with a DHCP client and a web server
    /// that answers one request and closes, as the firmware does.
    struct Module {
        wire: Wire,
        interface: Interface,
        sockets: SocketSet<'static>,
        dhcp: SocketHandle,
        http: SocketHandle,
        paused: bool,
    }

    impl Module {
        fn new() -> Self {
            let mut wire = Wire::default();
            let config = Config::new(HardwareAddress::Ethernet(EthernetAddress(MODULE_MAC)));
            let interface = Interface::new(config, &mut wire, Instant::ZERO);
            let mut sockets = SocketSet::new(Vec::new());
            let dhcp = sockets.add(dhcpv4::Socket::new());
            let mut http = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; 4096]),
                tcp::SocketBuffer::new(vec![0; 4096]),
            );
            http.listen(80).expect("listen");
            let http = sockets.add(http);
            Self {
                wire,
                interface,
                sockets,
                dhcp,
                http,
                paused: false,
            }
        }

        fn poll(&mut self, now: Duration) {
            let timestamp = Instant::from_micros(i64::try_from(now.as_micros()).expect("short"));
            self.interface
                .poll(timestamp, &mut self.wire, &mut self.sockets);
            let event = self.sockets.get_mut::<dhcpv4::Socket>(self.dhcp).poll();
            if let Some(dhcpv4::Event::Configured(config)) = event {
                self.interface.update_ip_addrs(|addresses| {
                    addresses.clear();
                    addresses.push(IpCidr::Ipv4(config.address)).expect("room");
                });
            }
            let http = self.sockets.get_mut::<tcp::Socket>(self.http);
            if http.can_recv() {
                http.recv(|data| (data.len(), ())).expect("recv");
                http.send_slice(RESPONSE).expect("send");
                http.close();
            }
            self.interface
                .poll(timestamp, &mut self.wire, &mut self.sockets);
        }
    }

    impl Station for Module {
        fn take_transmitted_frames(&mut self) -> Vec<Vec<u8>> {
            self.wire.outbound.drain(..).collect()
        }

        fn receive_frame(&mut self, frame: &[u8]) -> Delivery {
            if self.paused {
                return Delivery::Paused;
            }
            self.wire.inbound.push_back(frame.to_vec());
            Delivery::Accepted
        }
    }

    /// Runs the LAN and module for up to `limit` milliseconds of station time,
    /// until `done` holds.
    fn run(
        lan: &mut VirtualLan,
        module: &mut Module,
        clock: &mut Duration,
        limit: u64,
        mut done: impl FnMut(&mut VirtualLan) -> bool,
    ) -> bool {
        for _ in 0..limit {
            *clock += Duration::from_millis(1);
            module.poll(*clock);
            lan.poll(*clock, module);
            if done(lan) {
                return true;
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        false
    }

    #[test]
    fn a_dhcp_client_gets_the_lease_and_serves_a_forwarded_port() {
        let mut lan = VirtualLan::new(DEFAULT_LEASE);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        lan.forward(listener, 80).expect("forward");
        let mut module = Module::new();
        let mut clock = Duration::ZERO;

        // The module is not polled yet, so it has not asked for a lease.
        let early = TcpStream::connect(address).expect("connect");
        let refused = (0..1_000).any(|_| {
            lan.poll(clock, &mut module);
            std::thread::sleep(Duration::from_millis(1));
            lan.events
                .iter()
                .any(|event| matches!(event, Event::Refused { .. }))
        });
        assert!(refused, "{:?}", lan.events);
        let mut rest = Vec::new();
        let _ = (&early).read_to_end(&mut rest);
        assert!(rest.is_empty(), "no address yet: the host sees a close");

        assert!(run(&mut lan, &mut module, &mut clock, 20_000, |lan| lan
            .leased_address()
            .is_some()));
        assert!(lan.take_events().contains(&Event::Leased {
            client: MODULE_MAC,
            address: DEFAULT_LEASE.address
        }));

        let mut client = TcpStream::connect(address).expect("connect");
        client
            .write_all(b"GET /livedata.htm HTTP/1.0\r\n\r\n")
            .expect("request");
        client.set_nonblocking(true).expect("non-blocking");
        let mut response = Vec::new();
        let finished = run(&mut lan, &mut module, &mut clock, 20_000, |_| {
            let mut chunk = [0; 1024];
            match client.read(&mut chunk) {
                Ok(0) => true,
                Ok(read) => {
                    response.extend_from_slice(&chunk[..read]);
                    false
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
                Err(error) => panic!("{error}"),
            }
        });
        assert!(finished, "the module closes the connection");
        assert_eq!(response, RESPONSE);
        assert!(run(&mut lan, &mut module, &mut clock, 5_000, |lan| lan
            .connections
            .is_empty()));
        let events = lan.take_events();
        assert!(matches!(events[0], Event::Connected { port: 80, .. }));
        assert!(matches!(events.last(), Some(Event::Closed { .. })));
    }

    #[test]
    fn a_paused_station_keeps_its_frames_queued() {
        let mut lan = VirtualLan::new(DEFAULT_LEASE);
        let mut module = Module::new();
        module.paused = true;
        lan.wire.outbound.push_back(vec![0xFF; 20]);
        lan.poll(Duration::ZERO, &mut module);
        assert_eq!(lan.wire.outbound.len(), 1);
        module.paused = false;
        lan.poll(Duration::ZERO, &mut module);
        assert!(lan.wire.outbound.is_empty());
        assert_eq!(module.wire.inbound.pop_front().map(|f| f.len()), Some(60));
    }
}

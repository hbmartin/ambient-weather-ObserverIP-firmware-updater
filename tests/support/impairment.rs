//! An **Impairment proxy**: it relays one TFTP client's traffic to the updater
//! and back, and loses, duplicates and delays datagrams as a seeded generator
//! decides. Delayed datagrams arrive after later ones, so delays also reorder.
//!
//! The client sends its read request to [`Proxy::request`] and its replies to
//! wherever DATA came from. The updater sees one requester, [`Proxy::upstream`].
//! The generator's draws follow arrival order, so a seed picks the same
//! impairments only while datagrams arrive in the same order.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How the proxy treats each datagram. Chances are per thousand. Each copy
/// of a datagram is delayed, or not, on its own.
#[derive(Clone, Copy, Debug)]
pub struct Impairment {
    pub loss: u32,
    pub duplication: u32,
    pub delay: u32,
    pub shortest_delay: Duration,
    pub longest_delay: Duration,
}

/// What the proxy did.
#[derive(Clone, Copy, Debug, Default)]
pub struct Tally {
    pub lost: usize,
    pub duplicated: usize,
    pub delayed: usize,
}

impl std::ops::AddAssign for Tally {
    fn add_assign(&mut self, other: Self) {
        self.lost += other.lost;
        self.duplicated += other.duplicated;
        self.delayed += other.delayed;
    }
}

pub struct Proxy {
    /// Where the client sends its read request.
    pub request: SocketAddr,
    /// The requester the updater sees.
    pub upstream: SocketAddr,
    stop: Arc<AtomicBool>,
    relay: Option<JoinHandle<io::Result<Tally>>>,
}

impl Proxy {
    /// Relays between a client and the updater listening at `server`, with
    /// every socket on `address`.
    pub fn start(
        address: Ipv4Addr,
        server: SocketAddr,
        impairment: Impairment,
        seed: u64,
    ) -> io::Result<Self> {
        let bind = || {
            let socket = UdpSocket::bind((address, 0))?;
            socket.set_nonblocking(true)?;
            Ok::<_, io::Error>(socket)
        };
        let sockets = [bind()?, bind()?, bind()?];
        let request = sockets[REQUEST].local_addr()?;
        let upstream = sockets[UPSTREAM].local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let relay = {
            let stop = Arc::clone(&stop);
            let relay = Relay {
                sockets,
                server,
                impairment,
                generator: Generator(seed),
                queue: BinaryHeap::new(),
                sequence: 0,
                tally: Tally::default(),
            };
            thread::spawn(move || relay.run(&stop))
        };
        Ok(Self {
            request,
            upstream,
            stop,
            relay: Some(relay),
        })
    }

    /// Stops relaying, discards datagrams still held back, and returns what
    /// the proxy did.
    pub fn finish(mut self) -> io::Result<Tally> {
        self.stop.store(true, Ordering::Relaxed);
        self.relay
            .take()
            .expect("running")
            .join()
            .expect("relay thread")
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The client sends read requests here.
const REQUEST: usize = 0;
/// The client receives DATA from, and replies to, this socket.
const TRANSFER: usize = 1;
/// The updater sees this socket as the requester.
const UPSTREAM: usize = 2;

/// One copy of a datagram, held until `at`.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Held {
    at: Instant,
    sequence: u64,
    via: usize,
    to: SocketAddr,
    bytes: Vec<u8>,
}

struct Relay {
    sockets: [UdpSocket; 3],
    server: SocketAddr,
    impairment: Impairment,
    generator: Generator,
    queue: BinaryHeap<Reverse<Held>>,
    sequence: u64,
    tally: Tally,
}

impl Relay {
    fn run(mut self, stop: &AtomicBool) -> io::Result<Tally> {
        let mut client = None;
        let mut server_transfer = None;
        let mut buffer = [0; 1500];
        while !stop.load(Ordering::Relaxed) {
            let mut idle = true;
            for socket in [REQUEST, TRANSFER, UPSTREAM] {
                let (len, from) = match self.sockets[socket].recv_from(&mut buffer) {
                    Ok(received) => received,
                    Err(error) if quiet(&error) => continue,
                    Err(error) => return Err(error),
                };
                idle = false;
                let bytes = buffer[..len].to_vec();
                match socket {
                    REQUEST => {
                        client = Some(from);
                        self.hold(UPSTREAM, self.server, bytes);
                    }
                    TRANSFER => {
                        client = Some(from);
                        if let Some(to) = server_transfer {
                            self.hold(UPSTREAM, to, bytes);
                        }
                    }
                    _ => {
                        server_transfer = Some(from);
                        if let Some(to) = client {
                            self.hold(TRANSFER, to, bytes);
                        }
                    }
                }
            }
            let now = Instant::now();
            while self
                .queue
                .peek()
                .is_some_and(|Reverse(held)| held.at <= now)
            {
                let Reverse(held) = self.queue.pop().expect("peeked");
                // A lost send is one more impairment, not a failure of the proxy.
                let _ = self.sockets[held.via].send_to(&held.bytes, held.to);
            }
            if idle {
                thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(self.tally)
    }

    fn hold(&mut self, via: usize, to: SocketAddr, bytes: Vec<u8>) {
        let impairment = self.impairment;
        if self.generator.chance(impairment.loss) {
            self.tally.lost += 1;
            return;
        }
        let copies = if self.generator.chance(impairment.duplication) {
            self.tally.duplicated += 1;
            2
        } else {
            1
        };
        for _ in 0..copies {
            let delay = if self.generator.chance(impairment.delay) {
                self.tally.delayed += 1;
                self.generator
                    .between(impairment.shortest_delay, impairment.longest_delay)
            } else {
                Duration::ZERO
            };
            self.sequence += 1;
            self.queue.push(Reverse(Held {
                at: Instant::now() + delay,
                sequence: self.sequence,
                via,
                to,
                bytes: bytes.clone(),
            }));
        }
    }
}

fn quiet(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
    )
}

/// SplitMix64.
struct Generator(u64);

impl Generator {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn chance(&mut self, per_thousand: u32) -> bool {
        self.next() % 1000 < u64::from(per_thousand)
    }

    fn between(&mut self, shortest: Duration, longest: Duration) -> Duration {
        let span = u64::try_from((longest - shortest).as_micros()).unwrap_or(u64::MAX);
        shortest + Duration::from_micros(self.next() % (span + 1))
    }
}

//! A strict RFC 1350 read client. It keeps the first DATA's source as the
//! transfer ID, writes each block once and in order, refuses a block longer
//! than 512 bytes, acknowledges a duplicate block again, resends its last
//! packet when nothing new arrives, and dallies after the last block to
//! acknowledge it again if it comes back. Only progress moves what it resends
//! and when: a duplicate gets its ACK once, and the resend still repeats the
//! newest ACK on the newest schedule.
//!
//! The client asks the caller what it can see of the server ([`ServerState`])
//! before it starts, before each wait for a datagram, and as soon as one
//! arrives. A cancel ends the client at once. A client that starts after the
//! server exited sends nothing and returns. Once the client sees an exit, only
//! [`ClientTiming::drain`] ends it, not the dally or the give-up time, and it
//! reads only for an ERROR the server sent before it exited. It neither
//! resends nor takes DATA then: a block it handles once the exit shows was
//! never acknowledged to the server, so the server exited without knowing the
//! client had it.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

const BLOCK_SIZE: usize = 512;

#[derive(Clone, Copy, Debug)]
pub struct ClientTiming {
    /// Silence before the client resends its read request or last ACK.
    pub resend: Duration,
    /// Silence before the client gives up, while the server runs.
    pub give_up: Duration,
    /// How long the client stays after acknowledging the last block, while
    /// the server runs.
    pub dally: Duration,
    /// How long the client still reads for an ERROR once the server has
    /// exited: one the server sent just before it exited may still be on its
    /// way, held as long as a relay in between delays a datagram.
    pub drain: Duration,
}

/// What the caller can see of the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerState {
    /// It may still send.
    Running,
    /// It has exited: nothing more will come from it.
    // The in-process tests' server never exits under the client.
    #[allow(dead_code)]
    Exited,
    /// The caller wants the client to stop at once.
    #[allow(dead_code)]
    Cancelled,
}

/// What one read session delivered.
#[derive(Debug)]
pub struct Fetched {
    pub bytes: Vec<u8>,
    /// The last block arrived and was acknowledged before the server exited.
    pub complete: bool,
    /// The ERROR that ended the session, also when it came while the client
    /// dallied with every byte: the server had not seen the last ACK.
    pub error: Option<Vec<u8>>,
    /// The server exited while the client dallied.
    // The in-process tests never end a dally early.
    #[allow(dead_code)]
    pub settled: bool,
    /// The server exited before the last block arrived, or before the client
    /// started.
    #[allow(dead_code)]
    pub server_exited: bool,
}

/// Reads `filename` from the server listening at `server`, asking `state`
/// what the caller sees of it before it starts, before each receive, and after
/// each datagram.
///
/// # Errors
///
/// [`io::ErrorKind::Interrupted`] once `state` says [`ServerState::Cancelled`],
/// also before the first send, and errors from the socket or a server that
/// breaks the protocol.
pub fn fetch(
    socket: &UdpSocket,
    server: SocketAddr,
    filename: &str,
    timing: ClientTiming,
    state: &dyn Fn() -> ServerState,
) -> io::Result<Fetched> {
    // When the client first saw that the server had exited.
    let mut exited = None;
    observe(state, &mut exited)?;
    if exited.is_some() {
        // The server never learned of this client: nothing will answer a
        // request, and nothing it sent is on its way.
        return Ok(Fetched {
            bytes: Vec::new(),
            complete: false,
            error: None,
            settled: false,
            server_exited: true,
        });
    }
    socket.set_read_timeout(Some(Duration::from_millis(5)))?;
    let mut last = (read_request(filename), server);
    socket.send_to(&last.0, last.1)?;
    let (mut sent, mut heard) = (Instant::now(), Instant::now());
    let mut transfer_id = None;
    let mut next = 1_u32;
    let mut bytes = Vec::new();
    let mut finished = None;
    let mut buffer = [0; 1500];
    loop {
        let now = Instant::now();
        observe(state, &mut exited)?;
        let running = exited.is_none();
        let drained = exited.is_some_and(|at| now >= at + timing.drain);
        if let Some(at) = finished {
            if drained || (running && now >= at + timing.dally) {
                return Ok(Fetched {
                    bytes,
                    complete: true,
                    error: None,
                    settled: exited.is_some(),
                    server_exited: false,
                });
            }
        } else if drained || (running && now >= heard + timing.give_up) {
            return Ok(Fetched {
                bytes,
                complete: false,
                error: None,
                settled: false,
                server_exited: exited.is_some(),
            });
        } else if running && now >= sent + timing.resend {
            // Once the server has exited, nothing answers a resend.
            socket.send_to(&last.0, last.1)?;
            sent = now;
        }
        let (len, from) = match socket.recv_from(&mut buffer) {
            Ok(received) => received,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionRefused
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        // The exit may have shown while the client waited: what arrived with
        // it is handled as after it.
        observe(state, &mut exited)?;
        let packet = &buffer[..len];
        if transfer_id.is_some_and(|id| id != from) {
            continue;
        }
        match packet {
            // A block handled once the exit shows does not count.
            [0, 3, ..] if exited.is_some() => {}
            [0, 3, high, low, payload @ ..] => {
                let block = u32::from(u16::from_be_bytes([*high, *low]));
                if transfer_id.is_none() {
                    if block != 1 {
                        continue;
                    }
                    transfer_id = Some(from);
                }
                if payload.len() > BLOCK_SIZE {
                    return Err(io::Error::other(format!(
                        "DATA block {block} carries {} bytes",
                        payload.len()
                    )));
                }
                heard = now;
                let acknowledgment = vec![0, 4, *high, *low];
                if block == next && finished.is_none() {
                    bytes.extend_from_slice(payload);
                    next += 1;
                    if payload.len() < BLOCK_SIZE {
                        finished = Some(now);
                    }
                    last = (acknowledgment, from);
                    socket.send_to(&last.0, last.1)?;
                    sent = now;
                } else if block >= next {
                    return Err(io::Error::other(format!(
                        "DATA block {block} arrived before block {next}"
                    )));
                } else {
                    socket.send_to(&acknowledgment, from)?;
                }
            }
            [0, 5, ..] => {
                return Ok(Fetched {
                    bytes,
                    complete: finished.is_some(),
                    error: Some(packet.to_vec()),
                    settled: false,
                    server_exited: false,
                });
            }
            _ => {}
        }
    }
}

/// Asks `state` what the caller sees of the server, and notes in `exited`
/// when the client first saw it exit.
///
/// # Errors
///
/// [`io::ErrorKind::Interrupted`] once `state` says [`ServerState::Cancelled`].
fn observe(state: &dyn Fn() -> ServerState, exited: &mut Option<Instant>) -> io::Result<()> {
    match state() {
        ServerState::Cancelled => Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "the caller cancelled the client",
        )),
        ServerState::Exited => {
            exited.get_or_insert_with(Instant::now);
            Ok(())
        }
        ServerState::Running => Ok(()),
    }
}

fn read_request(filename: &str) -> Vec<u8> {
    let mut request = vec![0, 1];
    request.extend_from_slice(filename.as_bytes());
    request.extend_from_slice(b"\0octet\0");
    request
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    const TIMING: ClientTiming = ClientTiming {
        resend: Duration::from_secs(3),
        give_up: Duration::from_secs(12),
        dally: Duration::from_secs(13),
        drain: Duration::from_millis(500),
    };
    const DROP_SESSION: &[u8] = b"\0\x05\0\0Drop session";

    fn socket() -> UdpSocket {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket
    }

    /// Dally and give-up times that run out well before the drain does.
    const SHORT_WAITS: ClientTiming = ClientTiming {
        resend: Duration::from_secs(3),
        give_up: Duration::from_millis(200),
        dally: Duration::from_millis(200),
        drain: Duration::from_millis(1_500),
    };

    /// Asserts that nothing reaches `socket` within 200 ms. A receive error
    /// other than the timeout fails too: it does not show silence.
    fn assert_hears_nothing(socket: &UdpSocket, who: &str) {
        socket
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut buffer = [0; 600];
        match socket.recv_from(&mut buffer) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            heard => panic!("{who} got {heard:?}"),
        }
    }

    /// A client cancelled before it starts sends nothing, so a failed send
    /// cannot hide the cancel either.
    #[test]
    fn a_cancel_stops_the_client_at_once() {
        let (client, server) = (socket(), socket());
        let started = Instant::now();
        let error = fetch(&client, server.local_addr().unwrap(), "f", TIMING, &|| {
            ServerState::Cancelled
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_hears_nothing(&server, "the server");
    }

    /// A server that sends block 1 with `first` bytes and takes its ACK, then
    /// exits and sends `last`: `delay` after the client can see the exit or,
    /// with no delay, just before, so that `last` waits unread when the client
    /// first sees it. Returns what the client fetched, once it has checked
    /// that the client sent nothing after `last`.
    fn exit_and_send(first: usize, last: &[u8], delay: Duration, timing: ClientTiming) -> Fetched {
        let (client, server) = (socket(), socket());
        let requester = client.local_addr().unwrap();
        let (acknowledged, exited) = (AtomicBool::new(false), AtomicBool::new(false));
        let fetched = thread::scope(|scope| {
            scope.spawn(|| {
                let mut buffer = [0; 600];
                server.recv_from(&mut buffer).unwrap();
                let mut data = vec![0, 3, 0, 1];
                data.resize(4 + first, b'x');
                server.send_to(&data, requester).unwrap();
                let (len, _) = server.recv_from(&mut buffer).unwrap();
                assert_eq!(&buffer[..len], b"\0\x04\0\x01");
                acknowledged.store(true, Ordering::Relaxed);
                if !delay.is_zero() {
                    exited.store(true, Ordering::Relaxed);
                    thread::sleep(delay);
                    server.send_to(last, requester).unwrap();
                }
            });
            fetch(&client, server.local_addr().unwrap(), "f", timing, &|| {
                if delay.is_zero()
                    && acknowledged.load(Ordering::Relaxed)
                    && !exited.swap(true, Ordering::Relaxed)
                {
                    server.send_to(last, requester).unwrap();
                }
                if exited.load(Ordering::Relaxed) {
                    ServerState::Exited
                } else {
                    ServerState::Running
                }
            })
            .unwrap()
        });
        assert_hears_nothing(&server, "after its last datagram, the server");
        fetched
    }

    /// An ERROR the server sent right before it exited is still read.
    #[test]
    fn an_error_sent_just_before_the_exit_is_reported() {
        let fetched = exit_and_send(BLOCK_SIZE, DROP_SESSION, Duration::ZERO, TIMING);
        assert_eq!(fetched.error.as_deref(), Some(DROP_SESSION), "{fetched:?}");
        assert!(!fetched.complete);
    }

    /// An ERROR a relay delays past the exit, but within the drain, is read.
    #[test]
    fn an_error_delayed_past_the_exit_is_reported() {
        let fetched = exit_and_send(BLOCK_SIZE, DROP_SESSION, Duration::from_millis(100), TIMING);
        assert_eq!(fetched.error.as_deref(), Some(DROP_SESSION), "{fetched:?}");
        assert!(!fetched.complete);
    }

    /// Once the server has exited, the dally no longer ends the fetch: an
    /// ERROR that comes after the dally would have run out, but within the
    /// drain, is read.
    #[test]
    fn an_error_after_the_dally_but_within_the_drain_is_reported() {
        let fetched = exit_and_send(10, DROP_SESSION, Duration::from_millis(500), SHORT_WAITS);
        assert_eq!(fetched.error.as_deref(), Some(DROP_SESSION), "{fetched:?}");
        assert!(fetched.complete, "{fetched:?}");
    }

    /// Once the server has exited, the give-up time no longer ends the fetch
    /// either.
    #[test]
    fn an_error_after_the_give_up_time_but_within_the_drain_is_reported() {
        let fetched = exit_and_send(
            BLOCK_SIZE,
            DROP_SESSION,
            Duration::from_millis(500),
            SHORT_WAITS,
        );
        assert_eq!(fetched.error.as_deref(), Some(DROP_SESSION), "{fetched:?}");
        assert!(!fetched.complete, "{fetched:?}");
    }

    /// A last block that arrives after the server exited does not complete
    /// the transfer, and the client does not acknowledge it: the server
    /// exited without knowing the client had it.
    #[test]
    fn a_last_block_after_the_exit_does_not_complete_the_transfer() {
        let fetched = exit_and_send(
            BLOCK_SIZE,
            b"\0\x03\0\x02end",
            Duration::from_millis(100),
            TIMING,
        );
        assert!(
            !fetched.complete && !fetched.settled && fetched.server_exited,
            "{fetched:?}"
        );
        assert_eq!((fetched.bytes.len(), fetched.error), (BLOCK_SIZE, None));
    }

    /// The exit can show while the client waits for a datagram: a last block
    /// that arrives with it is neither counted nor acknowledged. Here the
    /// exit shows once the last block waits in the client's socket, after the
    /// client last asked and before it reads the block.
    #[test]
    fn a_last_block_that_arrives_with_the_exit_does_not_complete_the_transfer() {
        let (client, server) = (socket(), socket());
        let requester = client.local_addr().unwrap();
        let (acknowledged, sent_last) = (AtomicBool::new(false), AtomicBool::new(false));
        let fetched = thread::scope(|scope| {
            scope.spawn(|| {
                let mut buffer = [0; 600];
                server.recv_from(&mut buffer).unwrap();
                let mut data = vec![0, 3, 0, 1];
                data.resize(4 + BLOCK_SIZE, b'x');
                server.send_to(&data, requester).unwrap();
                let (len, _) = server.recv_from(&mut buffer).unwrap();
                assert_eq!(&buffer[..len], b"\0\x04\0\x01");
                acknowledged.store(true, Ordering::Relaxed);
            });
            fetch(&client, server.local_addr().unwrap(), "f", TIMING, &|| {
                if sent_last.load(Ordering::Relaxed) {
                    return ServerState::Exited;
                }
                if acknowledged.load(Ordering::Relaxed) {
                    server.send_to(b"\0\x03\0\x02end", requester).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(2);
                    let mut peeked = [0; 8];
                    while client.peek_from(&mut peeked).is_err() {
                        assert!(Instant::now() < deadline, "the last block never arrived");
                    }
                    sent_last.store(true, Ordering::Relaxed);
                }
                ServerState::Running
            })
            .unwrap()
        });
        assert!(
            !fetched.complete && !fetched.settled && fetched.server_exited,
            "{fetched:?}"
        );
        assert_eq!((fetched.bytes.len(), fetched.error), (BLOCK_SIZE, None));
        assert_hears_nothing(&server, "after the last block, the server");
    }

    /// A client that starts after the server exited sends nothing and returns
    /// at once: the server never learned of it, so nothing is on its way.
    #[test]
    fn a_client_started_after_the_exit_sends_nothing() {
        let (client, server) = (socket(), socket());
        let started = Instant::now();
        let fetched = fetch(&client, server.local_addr().unwrap(), "f", TIMING, &|| {
            ServerState::Exited
        })
        .unwrap();
        assert!(started.elapsed() < TIMING.drain, "{:?}", started.elapsed());
        assert!(
            fetched.server_exited && !fetched.complete && fetched.bytes.is_empty(),
            "{fetched:?}"
        );
        assert_eq!(fetched.error, None);
        assert_hears_nothing(&server, "the server");
    }

    /// A server that exits in the middle of a transfer ends the fetch once
    /// the drain has passed, not after the give-up time, and the fetch says
    /// so.
    #[test]
    fn a_server_exit_before_the_last_block_ends_the_fetch() {
        let (client, server) = (socket(), socket());
        let exited = AtomicBool::new(false);
        let started = Instant::now();
        let fetched = thread::scope(|scope| {
            scope.spawn(|| {
                let mut buffer = [0; 600];
                let (_, requester) = server.recv_from(&mut buffer).unwrap();
                let mut data = vec![0, 3, 0, 1];
                data.resize(4 + BLOCK_SIZE, b'x');
                server.send_to(&data, requester).unwrap();
                let (len, _) = server.recv_from(&mut buffer).unwrap();
                assert_eq!(&buffer[..len], b"\0\x04\0\x01");
                exited.store(true, Ordering::Relaxed);
            });
            fetch(&client, server.local_addr().unwrap(), "f", TIMING, &|| {
                if exited.load(Ordering::Relaxed) {
                    ServerState::Exited
                } else {
                    ServerState::Running
                }
            })
            .unwrap()
        });
        let took = started.elapsed();
        assert!(took >= TIMING.drain, "it drained: {took:?}");
        assert!(took < TIMING.drain + Duration::from_secs(1), "{took:?}");
        assert!(fetched.server_exited && !fetched.complete, "{fetched:?}");
        assert_eq!((fetched.bytes.len(), fetched.error), (BLOCK_SIZE, None));
    }
}

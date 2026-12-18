//! A strict RFC 1350 read client. It keeps the first DATA's source as the
//! transfer ID, writes each block once and in order, refuses a block longer
//! than 512 bytes, acknowledges a duplicate block again, resends its last
//! packet when nothing new arrives, and dallies after the last block to
//! acknowledge it again if it comes back. Only progress moves what it resends
//! and when: a duplicate gets its ACK once, and the resend still repeats the
//! newest ACK on the newest schedule.
//!
//! The caller tells the client on every pass what it can see of the server
//! ([`ServerState`]). A cancel ends the client at once, before it sends
//! anything. An exit ends a dally early, and ends a transfer that has not
//! finished, once the client has read for [`ClientTiming::drain`] more what
//! the server sent before it exited.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

const BLOCK_SIZE: usize = 512;

#[derive(Clone, Copy, Debug)]
pub struct ClientTiming {
    /// Silence before the client resends its read request or last ACK.
    pub resend: Duration,
    /// Silence before the client gives up.
    pub give_up: Duration,
    /// How long the client stays after acknowledging the last block, unless
    /// the server settles first.
    pub dally: Duration,
    /// How long the client still reads once the server has exited, without
    /// resending: an ERROR the server sent just before it exited may still
    /// be on its way, held as long as a relay in between delays a datagram.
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
    /// The last block arrived and was acknowledged.
    pub complete: bool,
    /// The ERROR that ended the session, also when it came while the client
    /// dallied with every byte: the server had not seen the last ACK.
    pub error: Option<Vec<u8>>,
    /// The server exited while the client dallied.
    // The in-process tests never end a dally early.
    #[allow(dead_code)]
    pub settled: bool,
    /// The server exited before the last block arrived.
    #[allow(dead_code)]
    pub server_exited: bool,
}

/// Reads `filename` from the server listening at `server`, asking `state` on
/// every pass what the caller sees of it.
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
    let cancelled = || {
        io::Error::new(
            io::ErrorKind::Interrupted,
            "the caller cancelled the client",
        )
    };
    if state() == ServerState::Cancelled {
        return Err(cancelled());
    }
    socket.set_read_timeout(Some(Duration::from_millis(5)))?;
    let mut last = (read_request(filename), server);
    socket.send_to(&last.0, last.1)?;
    let (mut sent, mut heard) = (Instant::now(), Instant::now());
    let mut transfer_id = None;
    let mut next = 1_u32;
    let mut bytes = Vec::new();
    let mut finished = None;
    // When the client first saw that the server had exited.
    let mut exited = None;
    let mut buffer = [0; 1500];
    loop {
        let now = Instant::now();
        match state() {
            ServerState::Cancelled => return Err(cancelled()),
            ServerState::Exited => {
                exited.get_or_insert(now);
            }
            ServerState::Running => {}
        }
        let drained = exited.is_some_and(|at| now >= at + timing.drain);
        if let Some(at) = finished {
            if drained || now >= at + timing.dally {
                return Ok(Fetched {
                    bytes,
                    complete: true,
                    error: None,
                    settled: exited.is_some(),
                    server_exited: false,
                });
            }
        } else if drained || now >= heard + timing.give_up {
            return Ok(Fetched {
                bytes,
                complete: false,
                error: None,
                settled: false,
                server_exited: exited.is_some(),
            });
        } else if exited.is_none() && now >= sent + timing.resend {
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
        let packet = &buffer[..len];
        if transfer_id.is_some_and(|id| id != from) {
            continue;
        }
        match packet {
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
        server
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut buffer = [0; 600];
        let heard = server.recv_from(&mut buffer);
        assert!(heard.is_err(), "the server got {heard:?}");
    }

    /// A server that sends block 1 and takes its ACK, then exits and sends
    /// `last`: `delay` after the client can see the exit or, with no delay,
    /// just before, so that `last` waits unread when the client first sees
    /// it. Returns what the client fetched.
    fn exit_and_send(last: &[u8], delay: Duration) -> Fetched {
        let (client, server) = (socket(), socket());
        let requester = client.local_addr().unwrap();
        let (acknowledged, exited) = (AtomicBool::new(false), AtomicBool::new(false));
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut buffer = [0; 600];
                server.recv_from(&mut buffer).unwrap();
                let mut data = vec![0, 3, 0, 1];
                data.resize(4 + BLOCK_SIZE, b'x');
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
            fetch(&client, server.local_addr().unwrap(), "f", TIMING, &|| {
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
        })
    }

    /// An ERROR the server sent right before it exited is still read.
    #[test]
    fn an_error_sent_just_before_the_exit_is_reported() {
        let fetched = exit_and_send(DROP_SESSION, Duration::ZERO);
        assert_eq!(fetched.error.as_deref(), Some(DROP_SESSION), "{fetched:?}");
        assert!(!fetched.complete);
    }

    /// An ERROR a relay delays past the exit, but within the drain, is read.
    #[test]
    fn an_error_delayed_past_the_exit_is_reported() {
        let fetched = exit_and_send(DROP_SESSION, Duration::from_millis(100));
        assert_eq!(fetched.error.as_deref(), Some(DROP_SESSION), "{fetched:?}");
        assert!(!fetched.complete);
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

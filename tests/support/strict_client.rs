//! A strict RFC 1350 read client. It keeps the first DATA's source as the
//! transfer ID, writes each block once and in order, refuses a block longer
//! than 512 bytes, acknowledges a duplicate block again, resends its last
//! packet when nothing new arrives, and dallies after the last block to
//! acknowledge it again if it comes back. Only progress moves what it resends
//! and when: a duplicate gets its ACK once, and the resend still repeats the
//! newest ACK on the newest schedule.
//!
//! A caller that can see the server's outcome may end the dally early: the
//! client then leaves as soon as the server has settled.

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
    /// The dally ended because the server settled, not because it ran out.
    // The in-process tests never end a dally early.
    #[allow(dead_code)]
    pub settled: bool,
}

/// Reads `filename` from the server listening at `server`. The dally ends
/// early once `settled` returns true.
pub fn fetch(
    socket: &UdpSocket,
    server: SocketAddr,
    filename: &str,
    timing: ClientTiming,
    settled: &dyn Fn() -> bool,
) -> io::Result<Fetched> {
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
        if let Some(at) = finished {
            let settled = settled();
            if settled || now >= at + timing.dally {
                return Ok(Fetched {
                    bytes,
                    complete: true,
                    error: None,
                    settled,
                });
            }
        } else if now >= heard + timing.give_up {
            return Ok(Fetched {
                bytes,
                complete: false,
                error: None,
                settled: false,
            });
        } else if now >= sent + timing.resend {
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

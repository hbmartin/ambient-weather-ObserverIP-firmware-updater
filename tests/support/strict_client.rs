//! A strict RFC 1350 read client. It keeps the first DATA's source as the
//! transfer ID, writes each block once and in order, acknowledges a
//! duplicate block again, resends its last packet when nothing arrives, and
//! dallies after the last block to acknowledge it again if it comes back.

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
    /// How long the client stays after acknowledging the last block.
    pub dally: Duration,
}

/// What one read session delivered.
#[derive(Debug)]
pub struct Fetched {
    pub bytes: Vec<u8>,
    /// The last block arrived and was acknowledged.
    pub complete: bool,
    /// The ERROR that ended the session.
    pub error: Option<Vec<u8>>,
}

/// Reads `filename` from the server listening at `server`.
pub fn fetch(
    socket: &UdpSocket,
    server: SocketAddr,
    filename: &str,
    timing: ClientTiming,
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
            if now >= at + timing.dally {
                return Ok(Fetched {
                    bytes,
                    complete: true,
                    error: None,
                });
            }
        } else if now >= heard + timing.give_up {
            return Ok(Fetched {
                bytes,
                complete: false,
                error: None,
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
                heard = now;
                if block == next && finished.is_none() {
                    bytes.extend_from_slice(payload);
                    next += 1;
                    if payload.len() < BLOCK_SIZE {
                        finished = Some(now);
                    }
                } else if block >= next {
                    return Err(io::Error::other(format!(
                        "DATA block {block} arrived before block {next}"
                    )));
                }
                last = (vec![0, 4, *high, *low], from);
                socket.send_to(&last.0, last.1)?;
                sent = now;
            }
            [0, 5, ..] if finished.is_none() => {
                return Ok(Fetched {
                    bytes,
                    complete: false,
                    error: Some(packet.to_vec()),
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

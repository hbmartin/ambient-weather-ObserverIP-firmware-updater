use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use crate::firmware::FirmwareImage;
use crate::udp;

pub(crate) const LISTEN_PORT: u16 = 69;
const BLOCK_SIZE: usize = 512;
const HEADER_LEN: usize = 4;
/// Both vendor apps receive TFTP packets into a 1500-byte buffer.
const PACKET_BUFFER_LEN: usize = 1500;

const RRQ: [u8; 2] = [0, 1];
const DATA: [u8; 2] = [0, 3];

/// The 16 bytes IP Tools.exe sends when it abandons a **Read session** (`0x140007940`):
/// ERROR code 0 and `Drop session`, without a trailing NUL.
const DROP_SESSION: &[u8] = b"\0\x05\0\0Drop session";

// Reserve a block number for a short terminal packet, including a zero-length one.
pub(crate) const MAX_IMAGE_LEN: usize = u16::MAX as usize * BLOCK_SIZE - 1;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Timing {
    /// Bound on each wait for a read request. `None` waits until the user stops the CLI.
    pub(crate) request_timeout: Option<Duration>,
    /// Wait for an ACK before resending the current block.
    pub(crate) retransmit_interval: Duration,
    /// Unacknowledged intervals one **Read session** may accumulate before it is dropped.
    pub(crate) timeouts_per_session: u32,
}

impl Timing {
    /// IP Tools.exe timing. Neither vendor app stops waiting for a read request. Windows
    /// arms a 2 s timer for each DATA packet (`0x140007619`), resends on expiry, and drops
    /// the session on the fifth (`0x140009f20`). Its counter resets only when a read
    /// request starts a session (`0x140007498`).
    pub(crate) const STANDARD: Self = Self {
        request_timeout: None,
        retransmit_interval: Duration::from_secs(2),
        timeouts_per_session: 5,
    };
}

/// A milestone worth reporting while the image is served.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Event {
    /// A read request started a **Read session**.
    ReadRequest { from: SocketAddr, filename: String },
    /// The session was dropped while `block` was unacknowledged. Serving continues.
    SessionDropped { block: u16 },
    /// The peer ended the session with a TFTP error. Serving continues.
    PeerError { code: u16, message: String },
}

enum SessionEnd {
    Completed,
    Dropped { block: u16 },
    PeerError { code: u16, message: String },
}

enum Reply {
    Acknowledged,
    LaterBlock,
    PeerError { code: u16, message: String },
    TimedOut,
}

/// Serve `firmware` until one **Read session** reaches **Transfer completion**.
///
/// Like both vendor apps, this accepts a read request from any address and in any mode,
/// and serves the loaded image whatever filename it names. Like IP Tools.exe, a session
/// that stalls is dropped and the listener waits for a new read request.
pub(crate) fn serve(
    listener: &UdpSocket,
    transfer: &UdpSocket,
    firmware: &FirmwareImage,
    timing: Timing,
    on_event: &mut impl FnMut(Event),
) -> io::Result<()> {
    let mut buffer = [0; PACKET_BUFFER_LEN];
    loop {
        let (peer, filename) = wait_for_read_request(listener, &mut buffer, timing)?;
        on_event(Event::ReadRequest {
            from: peer,
            filename,
        });
        // IP Tools.exe ignores ACKs that arrive while no session is active.
        udp::drain(transfer, &mut buffer)?;
        let event = match run_session(transfer, peer, firmware, timing, &mut buffer)? {
            SessionEnd::Completed => return Ok(()),
            SessionEnd::Dropped { block } => Event::SessionDropped { block },
            SessionEnd::PeerError { code, message } => Event::PeerError { code, message },
        };
        // IP Tools.exe ignores read requests while a session is active. Discard those
        // before telling the peer, so a request it sends in response is kept.
        udp::drain(listener, &mut buffer)?;
        if let Event::SessionDropped { .. } = event {
            // Both vendor apps ignore send failures.
            let _ = transfer.send_to(DROP_SESSION, peer);
        }
        on_event(event);
    }
}

fn wait_for_read_request(
    listener: &UdpSocket,
    buffer: &mut [u8],
    timing: Timing,
) -> io::Result<(SocketAddr, String)> {
    let deadline = timing
        .request_timeout
        .map(|timeout| Instant::now() + timeout);
    loop {
        let (size, source) = match deadline {
            None => udp::receive(listener, buffer)?,
            Some(deadline) => udp::receive_until(listener, buffer, deadline)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for a TFTP read request",
                )
            })?,
        };
        if let Some(filename) = read_request_filename(&buffer[..size]) {
            return Ok((source, filename));
        }
    }
}

/// Return the requested filename if `packet` is a read request.
///
/// Both vendor apps accept any packet with opcode 1. Neither checks the mode, options, or
/// terminators, and the Mac app (`0x100003d0b`) ignores options entirely.
fn read_request_filename(packet: &[u8]) -> Option<String> {
    let request = packet.strip_prefix(&RRQ)?;
    let name = request.split(|&byte| byte == 0).next().unwrap_or_default();
    Some(String::from_utf8_lossy(name).into_owned())
}

fn run_session(
    socket: &UdpSocket,
    peer: SocketAddr,
    firmware: &FirmwareImage,
    timing: Timing,
    buffer: &mut [u8],
) -> io::Result<SessionEnd> {
    let mut data = [0; HEADER_LEN + BLOCK_SIZE];
    data[..2].copy_from_slice(&DATA);
    let mut timeouts = 0;
    let payloads = firmware.bytes().chunks(BLOCK_SIZE).chain([&[][..]]);
    for (block, payload) in (1..=u16::MAX).zip(payloads) {
        data[2..HEADER_LEN].copy_from_slice(&block.to_be_bytes());
        data[HEADER_LEN..HEADER_LEN + payload.len()].copy_from_slice(payload);
        let packet = &data[..HEADER_LEN + payload.len()];
        loop {
            // Both vendor apps ignore send failures and rely on the peer or the timer.
            let _ = socket.send_to(packet, peer);
            let deadline = Instant::now() + timing.retransmit_interval;
            match await_reply(socket, buffer, block, deadline)? {
                Reply::Acknowledged => break,
                // IP Tools.exe resends the current block for an ACK past it (`0x1400076f9`).
                Reply::LaterBlock => {}
                Reply::PeerError { code, message } => {
                    return Ok(SessionEnd::PeerError { code, message });
                }
                Reply::TimedOut => {
                    timeouts += 1;
                    if timeouts >= timing.timeouts_per_session {
                        return Ok(SessionEnd::Dropped { block });
                    }
                }
            }
        }
        if payload.len() < BLOCK_SIZE {
            break;
        }
    }
    Ok(SessionEnd::Completed)
}

/// Wait for the peer's answer to DATA `block`, ignoring ACKs for earlier blocks.
///
/// Packets from any source count, as in both vendor apps.
fn await_reply(
    socket: &UdpSocket,
    buffer: &mut [u8],
    block: u16,
    deadline: Instant,
) -> io::Result<Reply> {
    while let Some((size, _)) = udp::receive_until(socket, buffer, deadline)? {
        match &buffer[..size] {
            [0, 4, high, low, ..] => {
                let acknowledged = u16::from_be_bytes([*high, *low]);
                if acknowledged == block {
                    return Ok(Reply::Acknowledged);
                }
                if acknowledged > block {
                    return Ok(Reply::LaterBlock);
                }
            }
            [0, 5, code_high, code_low, message @ ..] => {
                let message = message.split(|&byte| byte == 0).next().unwrap_or_default();
                return Ok(Reply::PeerError {
                    code: u16::from_be_bytes([*code_high, *code_low]),
                    message: String::from_utf8_lossy(message).into_owned(),
                });
            }
            _ => {}
        }
    }
    Ok(Reply::TimedOut)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_every_read_request_like_the_vendor_apps() {
        for (packet, filename) in [
            (&b"\0\x01boot.bin\0octet\0"[..], "boot.bin"),
            (b"\0\x01boot.bin\0binary\0", "boot.bin"),
            (b"\0\x01boot.bin\0netascii\0", "boot.bin"),
            (b"\0\x01boot.bin\0OcTeT\0blksize\x001024\0", "boot.bin"),
            (b"\0\x01boot.bin\0octet\0\0\0\0\0", "boot.bin"),
            (b"\0\x01boot.bin", "boot.bin"),
            (b"\0\x01\0octet\0", ""),
            (b"\0\x01", ""),
        ] {
            assert_eq!(
                read_request_filename(packet).as_deref(),
                Some(filename),
                "packet {packet:?}"
            );
        }
    }

    #[test]
    fn ignores_packets_without_the_read_request_opcode() {
        for packet in [
            &b"\0\x02image.bin\0octet\0"[..],
            b"\0\x03\0\x01data",
            b"\0\x04\0\x01",
            b"\0\x05\0\0Drop session",
            b"\x01\x01image.bin\0octet\0",
            b"\0",
            b"",
        ] {
            assert_eq!(read_request_filename(packet), None, "packet {packet:?}");
        }
    }
}

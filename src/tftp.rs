use std::cmp::Ordering;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use crate::firmware::FirmwareImage;
use crate::udp;

pub(crate) const LISTEN_PORT: u16 = 69;
const BLOCK_SIZE: usize = 512;
const HEADER_LEN: usize = 4;
/// Both vendor apps use 1500 bytes for the initial request. The Mac uses 516 in transfer.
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
    SessionDropped {
        peer: SocketAddr,
        block: u16,
        send_error: Option<String>,
    },
}

enum SessionEnd {
    Completed,
    Dropped {
        block: u16,
        send_error: Option<String>,
    },
}

#[derive(Debug, Eq, PartialEq)]
enum Reply {
    Acknowledged,
    LaterBlock,
    PeerError { code: u16, message: String },
}

/// Serve `firmware` until one **Read session** reaches **Transfer completion**.
///
/// Like both vendor apps, this accepts a read request from any address and serves the
/// loaded image whatever filename, mode, and options it names. Like IP Tools.exe, it
/// ignores read requests during a session, drops a session that stalls, and then waits
/// for a new read request. A **Peer abort** ends serving with an error.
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
        // Both vendor apps keep one transfer socket. IP Tools.exe reads and ignores ACKs
        // that arrive while no session is active (`0x140008320`).
        udp::drain(transfer, &mut buffer)?;
        match run_session(transfer, peer, firmware, timing, &mut buffer)? {
            SessionEnd::Completed => return Ok(()),
            SessionEnd::Dropped { block, send_error } => {
                drop_session(listener, transfer, peer, &mut buffer)?;
                on_event(Event::SessionDropped {
                    peer,
                    block,
                    send_error,
                });
            }
        }
    }
}

/// Abandon a stalled session as IP Tools.exe does (`0x140007940`).
///
/// IP Tools.exe reads each read request as it arrives and ignores it while a session is
/// active (`0x1400095b0`, `0x140007280`). Discard the requests queued during the session
/// before telling the peer, so only a request sent after the drop starts a new session.
fn drop_session(
    listener: &UdpSocket,
    transfer: &UdpSocket,
    peer: SocketAddr,
    buffer: &mut [u8],
) -> io::Result<()> {
    udp::drain(listener, buffer)?;
    // Both vendor apps ignore send failures.
    let _ = transfer.send_to(DROP_SESSION, peer);
    Ok(())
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
/// Neither vendor app checks the source address, mode, options, or terminators of a read
/// request (Mac `0x100003d0b`, Windows `0x140007280`). The filename is for diagnostics:
/// the Mac serves the selected image whatever name the request gives.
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
        let mut send_error = None;
        'await_ack: loop {
            send_data(socket, peer, packet, &mut send_error);
            let deadline = Instant::now() + timing.retransmit_interval;
            let mut resent_early = false;
            while let Some((size, from)) = udp::receive_until(socket, buffer, deadline)? {
                match read_reply(&buffer[..size], block) {
                    Some(Reply::Acknowledged) => break 'await_ack,
                    Some(Reply::LaterBlock) if !resent_early && Instant::now() < deadline => {
                        // A later ACK can prompt a resend without extending the deadline.
                        send_data(socket, peer, packet, &mut send_error);
                        resent_early = true;
                    }
                    Some(Reply::PeerError { code, message }) => {
                        return Err(peer_abort(from, code, &message));
                    }
                    _ => {}
                }
            }
            timeouts += 1;
            if timeouts >= timing.timeouts_per_session {
                return Ok(SessionEnd::Dropped { block, send_error });
            }
        }
        if payload.len() < BLOCK_SIZE {
            break;
        }
    }
    Ok(SessionEnd::Completed)
}

fn send_data(socket: &UdpSocket, peer: SocketAddr, packet: &[u8], send_error: &mut Option<String>) {
    if let Err(error) = socket.send_to(packet, peer) {
        *send_error = Some(error.to_string());
    }
}

/// Classify a reply to DATA `block`.
///
/// Both vendor apps accept replies from any source (Mac `0x1000040af`, Windows
/// `0x140008320`). DATA still goes to the requester, as in IP Tools.exe.
fn read_reply(packet: &[u8], block: u16) -> Option<Reply> {
    match packet {
        [0, 4, high, low, ..] => {
            let acknowledged = u16::from_be_bytes([*high, *low]);
            match acknowledged.cmp(&block) {
                Ordering::Equal => Some(Reply::Acknowledged),
                Ordering::Greater => Some(Reply::LaterBlock),
                Ordering::Less => None,
            }
        }
        [0, 5, code_high, code_low, message @ ..] => {
            let message = message.split(|&byte| byte == 0).next().unwrap_or_default();
            Some(Reply::PeerError {
                code: u16::from_be_bytes([*code_high, *code_low]),
                message: String::from_utf8_lossy(message).into_owned(),
            })
        }
        _ => None,
    }
}

/// Describe a **Peer abort**. After a peer ERROR, IP Tools.exe stops its timer and closes
/// the image but leaves the session active, so it serves no further request (`0x1400073a9`,
/// `0x140008452`). The CLI stops instead of waiting for requests it would never serve.
fn peer_abort(from: SocketAddr, code: u16, message: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        format!(
            "Received TFTP error {code} from {from} ({}). The transfer stopped. Keep the module powered and run the update again.",
            message.escape_debug()
        ),
    )
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    fn loopback_socket() -> UdpSocket {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        socket
    }

    #[test]
    fn accepts_read_requests_regardless_of_filename_mode_or_options() {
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

    #[test]
    fn drop_session_discards_queued_requests_before_telling_the_peer() {
        let (listener, transfer, client) =
            (loopback_socket(), loopback_socket(), loopback_socket());
        let mut buffer = [0; PACKET_BUFFER_LEN];
        client
            .send_to(b"\0\x01boot.bin\0octet\0", listener.local_addr().unwrap())
            .unwrap();
        // Wait until the request is queued, as one sent during the session would be.
        listener.peek_from(&mut buffer).unwrap();

        drop_session(
            &listener,
            &transfer,
            client.local_addr().unwrap(),
            &mut buffer,
        )
        .unwrap();

        let (len, from) = client.recv_from(&mut buffer).unwrap();
        assert_eq!(
            (&buffer[..len], from),
            (DROP_SESSION, transfer.local_addr().unwrap())
        );
        listener.set_nonblocking(true).unwrap();
        let error = listener
            .recv_from(&mut buffer)
            .expect_err("the request from the dropped session must not stay queued");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn a_peer_error_stops_serving() {
        let (transfer, client) = (loopback_socket(), loopback_socket());
        let peer = client.local_addr().unwrap();
        let image = FirmwareImage::new("test.bin".into(), vec![42]).unwrap();
        client
            .send_to(b"\0\x05\0\x02\x1b[2Jgone\0", transfer.local_addr().unwrap())
            .unwrap();

        let Err(error) = run_session(
            &transfer,
            peer,
            &image,
            Timing::STANDARD,
            &mut [0; PACKET_BUFFER_LEN],
        ) else {
            panic!("a peer error must end serving");
        };
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        let message = error.to_string();
        assert!(
            message.contains(&format!("TFTP error 2 from {peer} (\\u{{1b}}[2Jgone)")),
            "{message}"
        );
    }

    #[test]
    fn a_local_send_failure_is_reported_when_the_session_drops() {
        let transfer = loopback_socket();
        // An IPv4 socket cannot send to the IPv6 loopback address.
        let peer: SocketAddr = "[::1]:4000".parse().unwrap();
        let image = FirmwareImage::new("test.bin".into(), vec![42]).unwrap();
        let end = run_session(
            &transfer,
            peer,
            &image,
            Timing {
                retransmit_interval: Duration::from_millis(20),
                timeouts_per_session: 1,
                ..Timing::STANDARD
            },
            &mut [0; PACKET_BUFFER_LEN],
        )
        .unwrap();
        assert!(matches!(
            end,
            SessionEnd::Dropped { block: 1, send_error: Some(error) } if !error.is_empty()
        ));
    }
}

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
/// Check the listener during an ACK wait without changing the retransmit deadline.
const LISTENER_INTERVAL: Duration = Duration::from_millis(10);
const LISTENER_BATCH_LIMIT: usize = 8;
/// The most receive work allowed when switching between listening and sending DATA.
const QUEUE_CLEAR_LIMIT: usize = 256;
const QUEUE_CLEAR_TIMEOUT: Duration = Duration::from_millis(10);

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

/// The endpoints observed when the final DATA block was acknowledged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TransferCompletion {
    pub(crate) requester: SocketAddr,
    pub(crate) acknowledged_by: SocketAddr,
}

enum SessionEnd {
    Completed {
        acknowledged_by: SocketAddr,
    },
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
) -> io::Result<TransferCompletion> {
    let mut buffer = [0; PACKET_BUFFER_LEN];
    loop {
        let (peer, filename) = wait_for_read_request(listener, &mut buffer, timing)?;
        on_event(Event::ReadRequest {
            from: peer,
            filename,
        });
        // IP Tools.exe ignores replies while idle (`0x140008320`). Clear replies already
        // queued on our reused socket. Replies still in flight can arrive during this session.
        transfer.set_nonblocking(true)?;
        let cleared = clear_session_queue("transfer socket", || {
            transfer.recv_from(&mut buffer).map(|_| ())
        });
        let restore_transfer = transfer.set_nonblocking(false);
        cleared.and(restore_transfer)?;

        listener.set_nonblocking(true)?;
        let session = run_session(listener, transfer, peer, firmware, timing, &mut buffer);
        let restore_listener = listener.set_nonblocking(false);
        let session = session?;
        restore_listener?;
        match session {
            SessionEnd::Completed { acknowledged_by } => {
                return Ok(TransferCompletion {
                    requester: peer,
                    acknowledged_by,
                });
            }
            SessionEnd::Dropped { block, send_error } => {
                on_event(Event::SessionDropped {
                    peer,
                    block,
                    send_error,
                });
            }
        }
    }
}

/// Observe an empty listener queue before resuming service. Notify the peer even if the
/// backlog prevents resuming. A datagram can arrive between observing empty and notifying.
fn drop_session(
    listener: &UdpSocket,
    buffer: &mut [u8],
    notify_peer: impl FnOnce(),
) -> io::Result<()> {
    let cleared = clear_session_queue("listener", || listener.recv_from(buffer).map(|_| ()));
    notify_peer();
    cleared
}

fn clear_session_queue(queue: &str, receive: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let state = udp::discard_queued(
        QUEUE_CLEAR_LIMIT,
        Instant::now() + QUEUE_CLEAR_TIMEOUT,
        receive,
    )
    .map_err(|error| {
        io::Error::new(error.kind(), format!("clearing the TFTP {queue} ({error})"))
    })?;
    match state {
        udp::QueueState::Empty => Ok(()),
        udp::QueueState::BudgetExhausted => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("The TFTP {queue} backlog did not clear. The update stopped."),
        )),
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
/// Neither vendor app checks the source address, mode, options, or terminators of a read
/// request (Mac `0x100003d0b`, Windows `0x140007280`). The filename is for diagnostics:
/// the Mac serves the selected image whatever name the request gives.
fn read_request_filename(packet: &[u8]) -> Option<String> {
    let request = packet.strip_prefix(&RRQ)?;
    let name = request.split(|&byte| byte == 0).next().unwrap_or_default();
    Some(String::from_utf8_lossy(name).into_owned())
}

fn run_session(
    listener: &UdpSocket,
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
        let acknowledged_by = 'await_ack: loop {
            send_data(socket, peer, packet, &mut send_error);
            let deadline = Instant::now() + timing.retransmit_interval;
            let mut resent_early = false;
            while Instant::now() < deadline {
                udp::discard_queued(LISTENER_BATCH_LIMIT, deadline, || {
                    listener.recv_from(buffer).map(|_| ())
                })?;
                let slice_deadline = deadline.min(Instant::now() + LISTENER_INTERVAL);
                let Some((size, from)) = udp::receive_until(socket, buffer, slice_deadline)? else {
                    continue;
                };
                match read_reply(&buffer[..size], from, peer, block) {
                    Some(Reply::Acknowledged) => break 'await_ack from,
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
                drop_session(listener, buffer, || {
                    // Both vendor apps ignore send failures.
                    let _ = socket.send_to(DROP_SESSION, peer);
                })?;
                return Ok(SessionEnd::Dropped { block, send_error });
            }
        };
        if payload.len() < BLOCK_SIZE {
            return Ok(SessionEnd::Completed { acknowledged_by });
        }
    }
    Err(io::Error::other("firmware exceeds the TFTP block count"))
}

fn send_data(socket: &UdpSocket, peer: SocketAddr, packet: &[u8], send_error: &mut Option<String>) {
    if let Err(error) = socket.send_to(packet, peer) {
        *send_error = Some(error.to_string());
    }
}

/// Classify a reply to DATA `block`.
///
/// Accept replies from the requester IP, including when the reply port changes.
/// DATA still goes to the original requester endpoint, as in IP Tools.exe.
fn read_reply(packet: &[u8], from: SocketAddr, requester: SocketAddr, block: u16) -> Option<Reply> {
    if from.ip() != requester.ip() {
        return None;
    }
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

    fn active_listener() -> UdpSocket {
        let listener = loopback_socket();
        listener.set_nonblocking(true).unwrap();
        listener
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
    fn replies_must_come_from_the_requester_ip() {
        let requester = SocketAddr::from(([192, 0, 2, 20], 3000));
        let other_port = SocketAddr::from(([192, 0, 2, 20], 4000));
        let other_ip = SocketAddr::from(([192, 0, 2, 21], 3000));

        for (packet, reply) in [
            (&b"\0\x04\0\x01"[..], Reply::Acknowledged),
            (&b"\0\x04\0\x02"[..], Reply::LaterBlock),
            (
                &b"\0\x05\0\x02Access violation\0"[..],
                Reply::PeerError {
                    code: 2,
                    message: "Access violation".into(),
                },
            ),
        ] {
            assert_eq!(read_reply(packet, other_ip, requester, 1), None);
            assert_eq!(read_reply(packet, other_port, requester, 1), Some(reply));
        }
    }

    #[test]
    fn a_busy_session_queue_returns_a_backlog_error() {
        for queue in ["listener", "transfer socket"] {
            let error = clear_session_queue(queue, || Ok(())).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(
                error.to_string().contains(&format!("{queue} backlog")),
                "{error}"
            );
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
        listener.set_nonblocking(true).unwrap();

        drop_session(&listener, &mut buffer, || {
            let error = listener
                .peek_from(&mut [0; PACKET_BUFFER_LEN])
                .expect_err("the listener queue must be empty when notifying the peer");
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
            transfer
                .send_to(DROP_SESSION, client.local_addr().unwrap())
                .unwrap();
        })
        .unwrap();

        let (len, from) = client.recv_from(&mut buffer).unwrap();
        assert_eq!(
            (&buffer[..len], from),
            (DROP_SESSION, transfer.local_addr().unwrap())
        );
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
            &active_listener(),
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
            &active_listener(),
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

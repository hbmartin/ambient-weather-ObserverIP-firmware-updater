use std::cmp::Ordering;
use std::fmt;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{self, AtomicBool};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use crate::firmware::FirmwareImage;

pub(crate) const LISTEN_PORT: u16 = 69;
const BLOCK_SIZE: usize = 512;
const HEADER_LEN: usize = 4;
/// Both vendor apps use 1500 bytes for the initial request. The Mac uses 516 in transfer.
const PACKET_BUFFER_LEN: usize = 1500;
/// Datagrams received but not yet handled. This bounds memory only: a full inbox makes a
/// reader wait while the kernel keeps queuing, and nothing is discarded.
const INBOX_CAPACITY: usize = 64;
/// How often a reader waiting for a datagram checks whether serving has ended.
const READER_WAKE_INTERVAL: Duration = Duration::from_millis(50);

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

/// The socket a datagram arrived on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Port {
    /// UDP port 69, where read requests arrive.
    Listener,
    /// The OS-assigned port that sends DATA.
    Transfer,
}

impl fmt::Display for Port {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Listener => "TFTP listener",
            Self::Transfer => "TFTP transfer socket",
        })
    }
}

#[derive(Debug)]
struct Datagram {
    port: Port,
    bytes: Vec<u8>,
    from: SocketAddr,
}

/// Datagrams from both sockets, in the order the readers received them.
struct Inbox(Receiver<io::Result<Datagram>>);

impl Inbox {
    /// Wait for the next datagram until `deadline`, or without limit when it is `None`.
    ///
    /// At or after the deadline this still returns datagrams that have already arrived.
    /// IP Tools.exe handles pending socket notifications before its timer message runs.
    fn next(&self, deadline: Option<Instant>) -> io::Result<Option<Datagram>> {
        let received = match deadline {
            None => self.0.recv().map_err(|_| TryRecvError::Disconnected),
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match self.0.recv_timeout(remaining) {
                    Ok(datagram) => Ok(datagram),
                    Err(RecvTimeoutError::Timeout) => self.0.try_recv(),
                    Err(RecvTimeoutError::Disconnected) => Err(TryRecvError::Disconnected),
                }
            }
        };
        match received {
            Ok(datagram) => datagram.map(Some),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                Err(io::Error::other("the TFTP socket readers stopped"))
            }
        }
    }
}

/// Tell the readers to stop when serving ends, including when it ends with an error.
struct StopReaders<'a>(&'a AtomicBool);

impl Drop for StopReaders<'_> {
    fn drop(&mut self) {
        self.0.store(true, atomic::Ordering::Relaxed);
    }
}

/// Serve `firmware` until one **Read session** reaches **Transfer completion**.
///
/// Like both vendor apps, this accepts a read request from any address and serves the
/// loaded image whatever filename, mode, and options it names. Like IP Tools.exe, it
/// ignores read requests during a session, drops a session that stalls, and then waits
/// for a new read request. A **Peer abort** ends serving with an error.
///
/// Both sockets are read the whole time. As in the Mac app, each socket has its own reader
/// thread (`0x100003d0b`, `0x1000040af`). As in IP Tools.exe, which receives one datagram per
/// socket notification (`0x1400095b0`, `0x140008320`), datagrams are handled in arrival
/// order. Neither app drains, caps, or times its receive queues, so this does not either.
pub(crate) fn serve(
    listener: &UdpSocket,
    transfer: &UdpSocket,
    firmware: &FirmwareImage,
    timing: Timing,
    on_event: &mut impl FnMut(Event),
) -> io::Result<TransferCompletion> {
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let (sender, receiver) = mpsc::sync_channel(INBOX_CAPACITY);
        // Readers stop at their next wake or send, whichever of these drops comes first.
        let _stop_readers = StopReaders(&stop);
        for (socket, port) in [(listener, Port::Listener), (transfer, Port::Transfer)] {
            let (sender, stop) = (sender.clone(), &stop);
            scope.spawn(move || read_into(socket, port, &sender, stop));
        }
        drop(sender);
        serve_inbox(&Inbox(receiver), transfer, firmware, timing, on_event)
    })
}

/// Forward every datagram `socket` receives until `stop` is set or the inbox is gone.
/// A receive error is forwarded and ends this reader.
fn read_into(
    socket: &UdpSocket,
    port: Port,
    inbox: &SyncSender<io::Result<Datagram>>,
    stop: &AtomicBool,
) {
    let context = |error: io::Error| {
        io::Error::new(error.kind(), format!("receiving on the {port} ({error})"))
    };
    if let Err(error) = socket
        .set_nonblocking(false)
        .and_then(|()| socket.set_read_timeout(Some(READER_WAKE_INTERVAL)))
    {
        let _ = inbox.send(Err(context(error)));
        return;
    }
    let mut buffer = [0; PACKET_BUFFER_LEN];
    while !stop.load(atomic::Ordering::Relaxed) {
        let received = match socket.recv_from(&mut buffer) {
            Ok((size, from)) => Ok(Datagram {
                port,
                bytes: buffer[..size].to_vec(),
                from,
            }),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => Err(context(error)),
        };
        let failed = received.is_err();
        if inbox.send(received).is_err() || failed {
            break;
        }
    }
    let _ = socket.set_read_timeout(None);
}

fn serve_inbox(
    inbox: &Inbox,
    transfer: &UdpSocket,
    firmware: &FirmwareImage,
    timing: Timing,
    on_event: &mut impl FnMut(Event),
) -> io::Result<TransferCompletion> {
    loop {
        let (peer, filename) = wait_for_read_request(inbox, timing.request_timeout)?;
        on_event(Event::ReadRequest {
            from: peer,
            filename,
        });
        match run_session(inbox, transfer, peer, firmware, timing)? {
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

/// Wait for a read request on port 69 and discard every other datagram.
///
/// IP Tools.exe reads its transfer socket while idle and ignores what arrives there
/// (`0x140008320`). A read request on the transfer port is ignored too: the Mac acts only on
/// ACKs there (`0x1000040af`).
fn wait_for_read_request(
    inbox: &Inbox,
    request_timeout: Option<Duration>,
) -> io::Result<(SocketAddr, String)> {
    let deadline = request_timeout.map(|timeout| Instant::now() + timeout);
    loop {
        let datagram = inbox.next(deadline)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for a TFTP read request",
            )
        })?;
        if datagram.port == Port::Listener
            && let Some(filename) = read_request_filename(&datagram.bytes)
        {
            return Ok((datagram.from, filename));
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

/// Send `firmware` to `peer` until its final block is acknowledged or the session drops.
///
/// Replies count from either socket: IP Tools.exe handles an ACK or ERROR on port 69 like
/// one on its transfer socket (`0x140007280`). Read requests from either socket are ignored.
fn run_session(
    inbox: &Inbox,
    socket: &UdpSocket,
    peer: SocketAddr,
    firmware: &FirmwareImage,
    timing: Timing,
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
            // Datagrams that arrived by the deadline are handled before a timeout counts.
            while let Some(datagram) = inbox.next(Some(deadline))? {
                match read_reply(&datagram.bytes, datagram.from, peer, block) {
                    Some(Reply::Acknowledged) => break 'await_ack datagram.from,
                    Some(Reply::LaterBlock) if !resent_early && Instant::now() < deadline => {
                        // A later ACK can prompt a resend without extending the deadline.
                        send_data(socket, peer, packet, &mut send_error);
                        resent_early = true;
                    }
                    Some(Reply::PeerError { code, message }) => {
                        return Err(peer_abort(datagram.from, code, &message));
                    }
                    _ => {}
                }
            }
            timeouts += 1;
            if timeouts >= timing.timeouts_per_session {
                // Both vendor apps ignore send failures.
                let _ = socket.send_to(DROP_SESSION, peer);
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

    fn assert_silent(socket: &UdpSocket) {
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let error = socket
            .recv_from(&mut [0; PACKET_BUFFER_LEN])
            .expect_err("the server must not send another packet");
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
            "{error}"
        );
    }

    fn datagram(port: Port, bytes: &[u8], from: SocketAddr) -> Datagram {
        Datagram {
            port,
            bytes: bytes.to_vec(),
            from,
        }
    }

    /// An inbox holding `datagrams`. Keep the sender so an empty inbox waits instead of failing.
    fn scripted_inbox(
        datagrams: impl IntoIterator<Item = Datagram>,
    ) -> (Inbox, mpsc::Sender<io::Result<Datagram>>) {
        let (sender, receiver) = mpsc::channel();
        for datagram in datagrams {
            sender.send(Ok(datagram)).unwrap();
        }
        (Inbox(receiver), sender)
    }

    fn one_block_image() -> FirmwareImage {
        FirmwareImage::new("test.bin".into(), vec![42]).unwrap()
    }

    fn one_block_data() -> Vec<u8> {
        b"\0\x03\0\x01\x2a".to_vec()
    }

    /// Fail a session at its first timeout, after handling what is already queued.
    const FIRST_TIMEOUT_DROPS: Timing = Timing {
        request_timeout: None,
        retransmit_interval: Duration::ZERO,
        timeouts_per_session: 1,
    };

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
    fn waiting_discards_everything_but_a_read_request_on_port_69() {
        let requester = SocketAddr::from(([192, 0, 2, 20], 3000));
        let (inbox, _sender) = scripted_inbox([
            // A stale ACK from a dropped session must not count in the next one.
            datagram(Port::Transfer, b"\0\x04\0\x01", requester),
            datagram(Port::Transfer, DROP_SESSION, requester),
            datagram(
                Port::Transfer,
                b"\0\x01transfer-port.bin\0octet\0",
                requester,
            ),
            datagram(Port::Listener, b"\0\x04\0\x01", requester),
            datagram(Port::Listener, b"\0\x01boot.bin\0octet\0", requester),
        ]);

        assert_eq!(
            wait_for_read_request(&inbox, Some(Duration::ZERO)).unwrap(),
            (requester, "boot.bin".into())
        );
        assert!(inbox.next(Some(Instant::now())).unwrap().is_none());
        let error = wait_for_read_request(&inbox, Some(Duration::ZERO)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn an_ack_on_port_69_completes_a_block() {
        let (transfer, client) = (loopback_socket(), loopback_socket());
        let peer = client.local_addr().unwrap();
        let (inbox, _sender) = scripted_inbox([
            datagram(Port::Listener, b"\0\x01again.bin\0octet\0", peer),
            datagram(Port::Listener, b"\0\x04\0\x01", peer),
        ]);

        let end = run_session(
            &inbox,
            &transfer,
            peer,
            &one_block_image(),
            Timing::STANDARD,
        )
        .unwrap();
        assert!(
            matches!(end, SessionEnd::Completed { acknowledged_by } if acknowledged_by == peer)
        );
        let mut packet = [0; PACKET_BUFFER_LEN];
        let (len, from) = client.recv_from(&mut packet).unwrap();
        assert_eq!(
            (&packet[..len], from),
            (&one_block_data()[..], transfer.local_addr().unwrap())
        );
        assert_silent(&client);
    }

    #[test]
    fn replies_from_another_ip_are_ignored_on_both_ports() {
        let (transfer, client) = (loopback_socket(), loopback_socket());
        let peer = client.local_addr().unwrap();
        let other_ip = SocketAddr::from(([192, 0, 2, 21], peer.port()));
        let (inbox, _sender) = scripted_inbox([
            datagram(Port::Listener, b"\0\x04\0\x01", other_ip),
            datagram(Port::Transfer, b"\0\x04\0\x01", other_ip),
            datagram(Port::Listener, b"\0\x05\0\x02gone\0", other_ip),
        ]);

        let end = run_session(
            &inbox,
            &transfer,
            peer,
            &one_block_image(),
            FIRST_TIMEOUT_DROPS,
        )
        .unwrap();
        assert!(matches!(
            end,
            SessionEnd::Dropped {
                block: 1,
                send_error: None
            }
        ));
    }

    #[test]
    fn a_reply_that_arrived_by_the_deadline_counts_before_the_timeout() {
        let (transfer, client) = (loopback_socket(), loopback_socket());
        let peer = client.local_addr().unwrap();
        let (inbox, _sender) = scripted_inbox([datagram(Port::Transfer, b"\0\x04\0\x01", peer)]);

        let end = run_session(
            &inbox,
            &transfer,
            peer,
            &one_block_image(),
            FIRST_TIMEOUT_DROPS,
        )
        .unwrap();
        assert!(matches!(end, SessionEnd::Completed { .. }));
        let mut packet = [0; PACKET_BUFFER_LEN];
        let (len, _) = client.recv_from(&mut packet).unwrap();
        assert_eq!(&packet[..len], &one_block_data()[..], "DATA 1 is sent once");
        assert_silent(&client);
    }

    #[test]
    fn a_peer_error_on_either_port_stops_serving() {
        for port in [Port::Listener, Port::Transfer] {
            let (transfer, client) = (loopback_socket(), loopback_socket());
            let peer = client.local_addr().unwrap();
            let (inbox, _sender) =
                scripted_inbox([datagram(port, b"\0\x05\0\x02\x1b[2Jgone\0", peer)]);

            let Err(error) = run_session(
                &inbox,
                &transfer,
                peer,
                &one_block_image(),
                Timing::STANDARD,
            ) else {
                panic!("a peer error on the {port} must end serving");
            };
            assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
            let message = error.to_string();
            assert!(
                message.contains(&format!("TFTP error 2 from {peer} (\\u{{1b}}[2Jgone)")),
                "{message}"
            );
        }
    }

    #[test]
    fn a_local_send_failure_is_reported_when_the_session_drops() {
        let transfer = loopback_socket();
        // An IPv4 socket cannot send to the IPv6 loopback address.
        let peer: SocketAddr = "[::1]:4000".parse().unwrap();
        let (inbox, _sender) = scripted_inbox([]);
        let end = run_session(
            &inbox,
            &transfer,
            peer,
            &one_block_image(),
            FIRST_TIMEOUT_DROPS,
        )
        .unwrap();
        assert!(matches!(
            end,
            SessionEnd::Dropped { block: 1, send_error: Some(error) } if !error.is_empty()
        ));
    }

    #[test]
    fn a_receive_error_reaches_the_inbox_with_the_socket_name() {
        let (sender, receiver) = mpsc::sync_channel(1);
        sender
            .send(Err(io::Error::other(
                "receiving on the TFTP listener (gone)",
            )))
            .unwrap();
        drop(sender);
        let inbox = Inbox(receiver);

        let error = inbox.next(None).unwrap_err();
        assert!(error.to_string().contains("TFTP listener"), "{error}");
        let error = inbox.next(None).unwrap_err();
        assert!(error.to_string().contains("readers stopped"), "{error}");
    }
}

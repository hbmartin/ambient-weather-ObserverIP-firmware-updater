use std::cmp::Ordering;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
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
    /// The peer ended the session with a TFTP error. Serving continues.
    PeerError {
        from: SocketAddr,
        code: u16,
        message: String,
    },
}

enum SessionEnd {
    Completed,
    Restart(Event),
}

#[derive(Debug, Eq, PartialEq)]
enum Reply {
    Acknowledged,
    LaterBlock,
    PeerError { code: u16, message: String },
}

/// Serve `firmware` until the selected module acknowledges the terminal block.
///
/// Send the loaded image regardless of the requested filename, mode, and options.
/// A dropped or aborted session leaves the listener open for the module to try again.
pub(crate) fn serve(
    listener: &UdpSocket,
    mut transfer: UdpSocket,
    module_ip: Ipv4Addr,
    firmware: &FirmwareImage,
    timing: Timing,
    on_event: &mut impl FnMut(Event),
) -> io::Result<()> {
    let host_ip = transfer.local_addr()?.ip();
    let mut buffer = [0; PACKET_BUFFER_LEN];
    let mut request = wait_for_read_request(listener, module_ip, &mut buffer, timing)?;
    loop {
        let (peer, filename) = request;
        on_event(Event::ReadRequest {
            from: peer,
            filename,
        });

        listener.set_nonblocking(true)?;
        let session = run_session(listener, &transfer, peer, firmware, timing, &mut buffer);
        let restore_listener = listener.set_nonblocking(false);
        let session = session?;
        restore_listener?;
        let event = match session {
            SessionEnd::Completed => return Ok(()),
            SessionEnd::Restart(event) => event,
        };
        if let Event::SessionDropped { .. } = event {
            let _ = transfer.send_to(DROP_SESSION, peer);
        }
        on_event(event);

        request = wait_for_read_request(listener, module_ip, &mut buffer, timing)?;
        // Keep the previous socket bound until bind succeeds so the ports must differ.
        transfer = UdpSocket::bind((host_ip, 0)).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("binding a new TFTP transfer socket on {host_ip} ({error})"),
            )
        })?;
    }
}

fn wait_for_read_request(
    listener: &UdpSocket,
    module_ip: Ipv4Addr,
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
        if let Some(filename) = read_request_filename(&buffer[..size], source, module_ip) {
            return Ok((source, filename));
        }
    }
}

/// Extract the filename for diagnostics. The Mac serves the selected image for any RRQ name.
fn read_request_filename(packet: &[u8], from: SocketAddr, module_ip: Ipv4Addr) -> Option<String> {
    if from.ip() != module_ip {
        return None;
    }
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
        'await_ack: loop {
            send_data(socket, peer, packet, &mut send_error);
            let deadline = Instant::now() + timing.retransmit_interval;
            let mut resent_early = false;
            while Instant::now() < deadline {
                // Only discard a packet we observed before checking the transfer socket.
                // A retry that arrives during this wait gets another transfer check first.
                let listener_pending = udp::has_datagram(listener, buffer)?;
                let receive_deadline = deadline.min(Instant::now() + LISTENER_INTERVAL);
                let reply = udp::receive_until(socket, buffer, receive_deadline)?.and_then(
                    |(size, from)| {
                        read_reply(&buffer[..size], from, peer.ip(), block)
                            .map(|reply| (from, reply))
                    },
                );
                match reply {
                    Some((_, Reply::Acknowledged)) => {
                        if listener_pending && payload.len() == BLOCK_SIZE {
                            udp::discard_one(listener, buffer)?;
                        }
                        break 'await_ack;
                    }
                    Some((_, Reply::LaterBlock)) if !resent_early && Instant::now() < deadline => {
                        // A later ACK can prompt a resend without extending the deadline.
                        send_data(socket, peer, packet, &mut send_error);
                        resent_early = true;
                    }
                    Some((from, Reply::PeerError { code, message })) => {
                        // Transition to listening before consuming another listener datagram.
                        return Ok(SessionEnd::Restart(Event::PeerError {
                            from,
                            code,
                            message,
                        }));
                    }
                    _ => {}
                }
                if listener_pending {
                    udp::discard_one(listener, buffer)?;
                }
            }
            timeouts += 1;
            if timeouts >= timing.timeouts_per_session {
                return Ok(SessionEnd::Restart(Event::SessionDropped {
                    peer,
                    block,
                    send_error,
                }));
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

/// Accept replies from the requester IP, even if its source port changes.
fn read_reply(packet: &[u8], from: SocketAddr, peer_ip: IpAddr, block: u16) -> Option<Reply> {
    if from.ip() != peer_ip {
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

#[cfg(test)]
mod tests {
    use super::*;

    const SELECTED_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 20);

    #[test]
    fn accepts_the_selected_ips_read_requests_regardless_of_filename_mode_or_options() {
        let selected = SocketAddr::from((SELECTED_IP, 3000));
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
                read_request_filename(packet, selected, SELECTED_IP).as_deref(),
                Some(filename),
                "packet {packet:?}"
            );
        }
    }

    #[test]
    fn ignores_packets_without_the_read_request_opcode() {
        let selected = SocketAddr::from((SELECTED_IP, 3000));
        for packet in [
            &b"\0\x02image.bin\0octet\0"[..],
            b"\0\x03\0\x01data",
            b"\0\x04\0\x01",
            b"\0\x05\0\0Drop session",
            b"\x01\x01image.bin\0octet\0",
            b"\0",
            b"",
        ] {
            assert_eq!(
                read_request_filename(packet, selected, SELECTED_IP),
                None,
                "packet {packet:?}"
            );
        }
    }

    #[test]
    fn rejects_requests_and_replies_from_another_ip() {
        let selected = SocketAddr::from((SELECTED_IP, 4000));
        let unselected = SocketAddr::from(([192, 0, 2, 99], 4000));
        let request = b"\0\x01boot.bin\0octet\0";
        assert_eq!(
            read_request_filename(request, unselected, SELECTED_IP),
            None
        );

        let expected_ack = b"\0\x04\0\x01";
        let later_ack = b"\0\x04\0\x02";
        let error = b"\0\x05\0\x01File not found\0";
        for packet in [&expected_ack[..], later_ack, error] {
            assert_eq!(read_reply(packet, unselected, selected.ip(), 1), None);
        }
        assert_eq!(
            read_reply(expected_ack, selected, selected.ip(), 1),
            Some(Reply::Acknowledged)
        );
    }

    #[test]
    fn a_queued_peer_error_takes_priority_over_a_queued_read_request() {
        let listener = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let transfer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let peer = client.local_addr().unwrap();
        let image = FirmwareImage::new("test.bin".into(), vec![42]).unwrap();
        let mut buffer = [0; PACKET_BUFFER_LEN];

        client
            .send_to(
                b"\0\x05\0\x02Access violation\0",
                transfer.local_addr().unwrap(),
            )
            .unwrap();
        let request = b"\0\x01boot.bin\0octet\0";
        client
            .send_to(request, listener.local_addr().unwrap())
            .unwrap();

        let end = run_session(
            &listener,
            &transfer,
            peer,
            &image,
            Timing::STANDARD,
            &mut buffer,
        )
        .unwrap();
        assert!(
            matches!(end, SessionEnd::Restart(Event::PeerError { from, code: 2, .. }) if from == peer)
        );
        let (len, from) = listener
            .recv_from(&mut buffer)
            .expect("the retry should still be queued");
        assert_eq!((&buffer[..len], from), (&request[..], peer));
    }

    #[test]
    fn a_local_send_failure_is_reported_when_the_session_drops() {
        let listener = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let transfer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        // An IPv4 socket cannot send to the IPv6 loopback address.
        let peer: SocketAddr = "[::1]:4000".parse().unwrap();
        let image = FirmwareImage::new("test.bin".into(), vec![42]).unwrap();
        let end = run_session(
            &listener,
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
            SessionEnd::Restart(Event::SessionDropped {
                peer: destination, block: 1, send_error: Some(error)
            }) if destination == peer && !error.is_empty()
        ));
    }
}

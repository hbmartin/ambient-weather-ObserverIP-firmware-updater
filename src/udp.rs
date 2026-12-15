use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

pub(crate) fn is_unicast(address: Ipv4Addr) -> bool {
    !address.is_unspecified() && !address.is_broadcast() && !address.is_multicast()
}

/// Wait for a datagram with no deadline.
pub(crate) fn receive(socket: &UdpSocket, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
    socket.set_read_timeout(None)?;
    loop {
        match socket.recv_from(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// Check a nonblocking socket for a queued datagram without consuming it.
pub(crate) fn has_datagram(socket: &UdpSocket, buffer: &mut [u8]) -> io::Result<bool> {
    datagram_available(socket.peek_from(buffer))
}

/// Discard at most one datagram from a nonblocking socket.
pub(crate) fn discard_one(socket: &UdpSocket, buffer: &mut [u8]) -> io::Result<()> {
    datagram_available(socket.recv_from(buffer)).map(|_| ())
}

fn datagram_available(result: io::Result<(usize, SocketAddr)>) -> io::Result<bool> {
    match result {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Receive a datagram without letting interrupted reads extend the deadline.
pub(crate) fn receive_until(
    socket: &UdpSocket,
    buffer: &mut [u8],
    deadline: Instant,
) -> io::Result<Option<(usize, SocketAddr)>> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        socket.set_read_timeout(Some(remaining.max(Duration::from_micros(1))))?;
        match socket.recv_from(buffer) {
            Ok(packet) => return Ok(Some(packet)),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error),
        }
    }
}

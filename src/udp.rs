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

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum QueueState {
    Empty,
    BudgetExhausted,
}

/// Discard datagrams using a nonblocking receive, up to the attempt limit or deadline.
pub(crate) fn discard_queued(
    limit: usize,
    deadline: Instant,
    mut receive: impl FnMut() -> io::Result<()>,
) -> io::Result<QueueState> {
    for _ in 0..limit {
        if Instant::now() >= deadline {
            break;
        }
        match receive() {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(QueueState::Empty);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(QueueState::BudgetExhausted)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discarding_a_busy_queue_respects_the_attempt_limit_even_when_interrupted() {
        let mut attempts = 0;
        let state = discard_queued(8, Instant::now() + Duration::from_secs(3), || {
            attempts += 1;
            Err(io::ErrorKind::Interrupted.into())
        })
        .unwrap();

        assert_eq!(state, QueueState::BudgetExhausted);
        assert_eq!(attempts, 8);
    }

    #[test]
    fn discarding_stops_at_the_deadline() {
        let state = discard_queued(8, Instant::now(), || {
            panic!("the deadline expired before the first receive")
        })
        .unwrap();

        assert_eq!(state, QueueState::BudgetExhausted);
    }
}

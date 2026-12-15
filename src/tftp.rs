use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

use crate::firmware::FirmwareImage;
use crate::udp;

pub(crate) const LISTEN_PORT: u16 = 69;
const BLOCK_SIZE: usize = 512;
const HEADER_LEN: usize = 4;
const MAX_REQUEST_LEN: usize = 512;

// Reserve a block number for a short terminal packet, including a zero-length one.
pub(crate) const MAX_IMAGE_LEN: usize = u16::MAX as usize * BLOCK_SIZE - 1;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Timing {
    pub(crate) request_timeout: Duration,
    pub(crate) ack_timeout: Duration,
    pub(crate) retries: usize,
}

impl Timing {
    pub(crate) const STANDARD: Self = Self {
        request_timeout: Duration::from_secs(60),
        ack_timeout: Duration::from_secs(2),
        retries: 5,
    };
}

pub(crate) fn serve(
    listener: &UdpSocket,
    transfer: &UdpSocket,
    module_ip: Ipv4Addr,
    firmware: &FirmwareImage,
    timing: Timing,
) -> io::Result<()> {
    let mut buffer = [0; HEADER_LEN + BLOCK_SIZE + 1];
    let deadline = Instant::now() + timing.request_timeout;
    let peer = loop {
        let Some((size, source)) = udp::receive_until(listener, &mut buffer, deadline)? else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out waiting for a TFTP read request from {module_ip}"),
            ));
        };
        if source.ip() == module_ip && is_octet_read_request(&buffer[..size]) {
            break source;
        }
    };

    // A connected UDP socket only accepts replies from the client IP and port in the RRQ.
    transfer.connect(peer)?;
    let mut data = [0; HEADER_LEN + BLOCK_SIZE];
    data[..2].copy_from_slice(&3_u16.to_be_bytes());
    let payloads = firmware.bytes().chunks(BLOCK_SIZE).chain([&[][..]]);
    for (block, payload) in (1..=u16::MAX).zip(payloads) {
        data[2..HEADER_LEN].copy_from_slice(&block.to_be_bytes());
        data[HEADER_LEN..HEADER_LEN + payload.len()].copy_from_slice(payload);
        send_block(
            transfer,
            &data[..HEADER_LEN + payload.len()],
            &mut buffer,
            block,
            timing,
        )?;
        if payload.len() < BLOCK_SIZE {
            break;
        }
    }
    Ok(())
}

fn is_octet_read_request(packet: &[u8]) -> bool {
    if packet.len() > MAX_REQUEST_LEN {
        return false;
    }
    let Some(payload) = packet
        .strip_prefix(&[0, 1])
        .and_then(|bytes| bytes.strip_suffix(&[0]))
    else {
        return false;
    };
    let mut fields = payload.split(|&byte| byte == 0);
    let (Some(name), Some(mode)) = (fields.next(), fields.next()) else {
        return false;
    };
    if name.is_empty() || !mode.eq_ignore_ascii_case(b"octet") {
        return false;
    }
    // Like the Mac updater, serve the selected image with the standard block size.
    // A DATA response lets clients fall back to that size if they proposed options.
    while let Some(option) = fields.next() {
        if option.is_empty() || fields.next().is_none_or(|value| value.is_empty()) {
            return false;
        }
    }
    true
}

fn send_block(
    socket: &UdpSocket,
    data: &[u8],
    buffer: &mut [u8],
    block: u16,
    timing: Timing,
) -> io::Result<()> {
    let [high, low] = block.to_be_bytes();
    for _ in 0..=timing.retries {
        socket.send(data)?;
        let deadline = Instant::now() + timing.ack_timeout;
        while let Some((size, _)) = udp::receive_until(socket, buffer, deadline)? {
            match &buffer[..size] {
                [0, 4, ack_high, ack_low] if *ack_high == high && *ack_low == low => return Ok(()),
                [0, 5, code_high, code_low, message @ .., 0] => {
                    let code = u16::from_be_bytes([*code_high, *code_low]);
                    let message = String::from_utf8_lossy(message).escape_debug().to_string();
                    return Err(io::Error::other(format!(
                        "TFTP peer error {code} ({message})"
                    )));
                }
                _ => {}
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("timed out waiting for TFTP ACK for block {block}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_octet_rrq_with_or_without_options() {
        assert!(is_octet_read_request(b"\0\x01boot.bin\0octet\0"));
        assert!(is_octet_read_request(
            b"\0\x01boot.bin\0OcTeT\0blksize\x001024\0"
        ));
    }

    #[test]
    fn ignores_requests_outside_the_read_only_octet_protocol() {
        for packet in [
            &b"\0\x02image.bin\0octet\0"[..],
            b"\0\x01image.bin\0netascii\0",
            b"\0\x01image.bin\0octet",
            b"\0\x01image.bin\0octet\0blksize\0",
            b"\0\x01\0octet\0",
        ] {
            assert!(!is_octet_read_request(packet), "accepted {packet:?}");
        }
    }
}

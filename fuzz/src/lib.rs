//! Properties of the CLI's packet parsers, for the fuzz targets. The crate
//! compiles the CLI's own modules, so the targets exercise the shipped code.

// The CLI's modules carry code that no target calls.
#![allow(dead_code)]

#[path = "../../src/asix.rs"]
mod asix;
#[path = "../../src/firmware.rs"]
mod firmware;
#[path = "../../src/tftp.rs"]
mod tftp;
#[path = "../../src/udp.rs"]
mod udp;

use std::net::{Ipv4Addr, SocketAddr};

use asix::Module;
use firmware::FirmwareImage;
use tftp::Reply;

/// A packet is a read request exactly when it starts with opcode 1. The
/// filename is everything before the first NUL, with invalid UTF-8 replaced.
pub fn read_request_filename(packet: &[u8]) {
    let filename = tftp::read_request_filename(packet);
    let Some(request) = packet.strip_prefix(&[0, 1]) else {
        assert_eq!(filename, None, "{packet:02x?}");
        return;
    };
    let filename = filename.unwrap_or_else(|| panic!("a read request: {packet:02x?}"));
    assert!(!filename.contains('\0'), "{filename:?}");
    let name = request.split(|&byte| byte == 0).next().unwrap_or_default();
    assert_eq!(filename, String::from_utf8_lossy(name));
}

/// `data` is a flag byte, the block awaited, the reply's source port, and the
/// reply. Only a reply from the requester's IP counts, from any port. An ACK
/// for the block awaited acknowledges it, an ACK for a later block is a later
/// block, and an earlier ACK is ignored. An ERROR carries its code and the
/// message before the first NUL, with invalid UTF-8 replaced. Anything else is
/// ignored.
pub fn read_reply(data: &[u8]) {
    let [
        flags,
        block_high,
        block_low,
        port_high,
        port_low,
        packet @ ..,
    ] = data
    else {
        return;
    };
    let block = u16::from_be_bytes([*block_high, *block_low]);
    let requester = SocketAddr::from((Ipv4Addr::new(192, 0, 2, 100), 3000));
    let from_ip = if flags & 1 == 0 {
        requester.ip()
    } else {
        Ipv4Addr::new(192, 0, 2, 101).into()
    };
    let from = SocketAddr::new(from_ip, u16::from_be_bytes([*port_high, *port_low]));
    let reply = tftp::read_reply(packet, from, requester, block);
    if from.ip() != requester.ip() {
        assert_eq!(reply, None);
        return;
    }
    assert_eq!(
        tftp::read_reply(packet, requester, requester, block),
        reply,
        "the source port must not matter"
    );
    match packet {
        [0, 4, high, low, ..] => {
            let acknowledged = u16::from_be_bytes([*high, *low]);
            let expected = match acknowledged.cmp(&block) {
                std::cmp::Ordering::Equal => Some(Reply::Acknowledged),
                std::cmp::Ordering::Greater => Some(Reply::LaterBlock),
                std::cmp::Ordering::Less => None,
            };
            assert_eq!(reply, expected);
        }
        [0, 5, code_high, code_low, message @ ..] => {
            let Some(Reply::PeerError {
                code,
                message: text,
            }) = reply
            else {
                panic!("an ERROR: {packet:02x?}");
            };
            assert_eq!(code, u16::from_be_bytes([*code_high, *code_low]));
            assert!(!text.contains('\0'), "{text:?}");
            let message = message.split(|&byte| byte == 0).next().unwrap_or_default();
            assert_eq!(text, String::from_utf8_lossy(message));
        }
        _ => assert_eq!(reply, None, "{packet:02x?}"),
    }
}

/// A Search reply is accepted exactly when it is long enough to hold the
/// module's address, starts with the ASIX signature, and names a unicast MAC
/// and IPv4 address. The expectation is written out here from those rules,
/// not from the CLI's helpers. The name shown has no control characters, and
/// an Upgrade request for the module repeats the reply's name and MAC.
pub fn search_reply(packet: &[u8]) {
    let parsed = Module::from_search_reply(packet);
    assert_eq!(parsed.is_some(), accepted(packet), "{packet:02x?}");
    let Some(module) = parsed else {
        return;
    };
    let address = Ipv4Addr::new(packet[0x22], packet[0x23], packet[0x24], packet[0x25]);
    assert_eq!(module.address, address);
    let name = module.display_name();
    assert!(!name.chars().any(char::is_control), "{name:?}");
    let image = FirmwareImage::new("image.bin".into(), vec![0; 1]).expect("an image");
    let request = module.upgrade_request(Ipv4Addr::new(192, 0, 2, 1), &image);
    assert_eq!(request[..8], *b"ASIXXISA");
    assert_eq!(request[0x0a..0x20], packet[0x0a..0x20]);
}

/// Whether a Search reply names a module: at least 0x26 bytes, `ASIXXISA`, a
/// MAC at 0x1a that is neither all zero nor a group address (I/G bit set),
/// and an IPv4 address at 0x22 that is not 0.0.0.0, 255.255.255.255 or in
/// 224.0.0.0/4.
fn accepted(packet: &[u8]) -> bool {
    let Some(packet) = packet.get(..0x26) else {
        return false;
    };
    let mac = &packet[0x1a..0x20];
    let ip = &packet[0x22..0x26];
    packet.starts_with(b"ASIXXISA")
        && mac != [0; 6]
        && mac[0] & 0x01 == 0
        && ip != [0; 4]
        && ip != [0xFF; 4]
        && ip[0] & 0xF0 != 0xE0
}

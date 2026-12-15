use std::net::{SocketAddr, SocketAddrV4};
use std::thread;
use std::time::Duration;

use super::*;
use crate::asix;

const HOST: Ipv4Addr = Ipv4Addr::LOCALHOST;
const DEVICE_MAC: &str = "00:0E:C6:10:20:30";
const READ_REQUEST: &[u8] = b"\0\x01device-request.bin\0octet\0";

fn loopback_socket() -> UdpSocket {
    let socket = UdpSocket::bind((HOST, 0)).expect("binding the loopback simulator");
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("setting the simulator read timeout");
    socket
}

fn search_reply() -> [u8; 70] {
    let mut reply = [0; 70];
    reply[..9].copy_from_slice(b"ASIXXISA\x01");
    reply[10..25].copy_from_slice(b"ObserverIP-Test");
    reply[26..32].copy_from_slice(&[0, 14, 198, 16, 32, 48]);
    reply[34..38].copy_from_slice(&[127, 0, 0, 1]);
    reply
}

fn receive(socket: &UdpSocket) -> (Vec<u8>, SocketAddr) {
    let mut packet = [0; 1024];
    let (len, peer) = socket
        .recv_from(&mut packet)
        .expect("receiving a simulator datagram");
    (packet[..len].to_vec(), peer)
}

fn acknowledge(socket: &UdpSocket, peer: SocketAddr, block: u16) {
    let [high, low] = block.to_be_bytes();
    socket
        .send_to(&[0, 4, high, low], peer)
        .expect("acknowledging TFTP data");
}

#[test]
fn discovers_one_mac_and_transfers_a_full_image_after_an_immediate_rrq() {
    let discovery = loopback_socket();
    let search_server = loopback_socket();
    let search_port = search_server.local_addr().unwrap().port();
    let control = loopback_socket();
    let control_port = control.local_addr().unwrap().port();
    let session = SelectedUpdate::bind(HOST, 0, 0).unwrap();
    let listener = session.listener.local_addr().unwrap();
    let source = session.trigger.local_addr().unwrap();
    let transfer = session.transfer.local_addr().unwrap();
    let image = FirmwareImage::new(
        "candidate.bin".into(),
        (0..374319_u32)
            .flat_map(u32::to_be_bytes)
            .take(374319)
            .collect(),
    )
    .unwrap();

    thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let client = loopback_socket();
            for _ in 0..3 {
                let (request, requester) = receive(&search_server);
                assert_eq!(request, b"ASIXXISA\0");
                search_server.send_to(b"ASIXXISA\x01", requester).unwrap();
                search_server.send_to(&search_reply(), requester).unwrap();
            }

            let (trigger, trigger_source) = receive(&control);
            assert_eq!(trigger_source, source);
            let mut expected = [0; 164];
            let prefix =
                b"ASIXXISA\x05\x00ObserverIP-Test\x00\x00\x0e\xc6\x10\x20\x30\x7f\x00\x00\x01candidate.bin";
            expected[..prefix.len()].copy_from_slice(prefix);
            assert_eq!(trigger, expected);
            client.send_to(READ_REQUEST, listener).unwrap();

            let mut received = Vec::new();
            for block in 1..=732_u16 {
                let (packet, peer) = receive(&client);
                assert_eq!(peer, transfer);
                let [high, low] = block.to_be_bytes();
                assert_eq!(packet[..4], [0, 3, high, low], "DATA block {block}");
                let expected_len = if block == 732 { 47 } else { 512 };
                assert_eq!(packet.len() - 4, expected_len, "DATA block {block} length");
                received.extend_from_slice(&packet[4..]);
                acknowledge(&client, peer, block);
            }
            received
        });

        let devices = asix::discover_on(
            &discovery,
            SocketAddrV4::new(HOST, search_port),
            Duration::from_millis(500),
        )
        .unwrap();
        assert_eq!(
            devices.len(),
            1,
            "duplicate replies should describe one module"
        );
        let module = asix::select_module(&devices, DEVICE_MAC.parse().unwrap()).unwrap();
        assert_eq!(module.display_name(), "ObserverIP-Test");
        assert_eq!(module.address, HOST);
        session
            .transfer(module, control_port, &image, Timing::STANDARD)
            .unwrap();
        assert_eq!(peer.join().unwrap(), image.bytes());
    });
}

#[test]
fn retransmits_on_the_same_port_and_sends_an_empty_terminal_block() {
    let control = loopback_socket();
    let control_port = control.local_addr().unwrap().port();
    let session = SelectedUpdate::bind(HOST, 0, 0).unwrap();
    let listener = session.listener.local_addr().unwrap();
    let module = Module::from_search_reply(&search_reply()).unwrap();
    let image = FirmwareImage::new("test.bin".into(), vec![0x31; 512]).unwrap();
    let timing = Timing {
        ack_timeout: Duration::from_millis(80),
        ..Timing::STANDARD
    };

    thread::scope(|scope| {
        scope.spawn(|| {
            let client = loopback_socket();
            let other = loopback_socket();
            receive(&control);
            client.send_to(READ_REQUEST, listener).unwrap();
            let (first, transfer) = receive(&client);
            assert_ne!(transfer, listener, "DATA must use a distinct transfer port");
            assert_eq!(first[..4], [0, 3, 0, 1]);
            assert_eq!(first[4..], *image.bytes());

            // The real ACK is lost. An ACK from another transfer ID cannot advance the block.
            acknowledge(&other, transfer, 1);
            let (retry, same_port) = receive(&client);
            assert_eq!(retry, first);
            assert_eq!(same_port, transfer);
            acknowledge(&client, transfer, 1);

            let (last, peer) = receive(&client);
            assert_eq!(peer, transfer);
            assert_eq!(last, [0, 3, 0, 2]);
            // A stale ACK for the preceding block cannot finish the transfer.
            acknowledge(&client, transfer, 1);
            let (repeated_last, _) = receive(&client);
            assert_eq!(repeated_last, last);
            acknowledge(&client, transfer, 2);
        });
        session
            .transfer(&module, control_port, &image, timing)
            .unwrap();
    });
}

#[test]
fn fails_when_the_receiver_never_acknowledges_data() {
    let control = loopback_socket();
    let control_port = control.local_addr().unwrap().port();
    let session = SelectedUpdate::bind(HOST, 0, 0).unwrap();
    let listener = session.listener.local_addr().unwrap();
    let module = Module::from_search_reply(&search_reply()).unwrap();
    let image = FirmwareImage::new("test.bin".into(), vec![0x31; 47]).unwrap();
    let timing = Timing {
        ack_timeout: Duration::from_millis(80),
        retries: 1,
        ..Timing::STANDARD
    };

    thread::scope(|scope| {
        scope.spawn(|| {
            let client = loopback_socket();
            receive(&control);
            client.send_to(READ_REQUEST, listener).unwrap();
            let (data, sender) = receive(&client);
            assert_eq!(data.len(), 51);
            assert_eq!(
                receive(&client),
                (data, sender),
                "retry must resend the same DATA"
            );
        });
        let error = session
            .transfer(&module, control_port, &image, timing)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("TFTP ACK for block 1"));
    });
}

#[test]
fn ignores_an_rrq_from_an_address_other_than_the_selected_module() {
    let listener = loopback_socket();
    let transfer = loopback_socket();
    let unselected = loopback_socket();
    unselected
        .send_to(READ_REQUEST, listener.local_addr().unwrap())
        .unwrap();
    let image = FirmwareImage::new("test.bin".into(), vec![1]).unwrap();
    let timing = Timing {
        request_timeout: Duration::from_millis(80),
        ..Timing::STANDARD
    };
    let error = tftp::serve(
        &listener,
        &transfer,
        Ipv4Addr::new(127, 0, 0, 2),
        &image,
        timing,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(
        error
            .to_string()
            .contains("TFTP read request from 127.0.0.2")
    );
}

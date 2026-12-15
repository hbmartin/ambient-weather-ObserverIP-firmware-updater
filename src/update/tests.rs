use std::net::{SocketAddr, SocketAddrV4};
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::asix;

const HOST: Ipv4Addr = Ipv4Addr::LOCALHOST;
const DEVICE_MAC: &str = "00:0E:C6:10:20:30";
const READ_REQUEST: &[u8] = b"\0\x01device-request.bin\0octet\0";
const DROP_SESSION: &[u8] = b"\0\x05\0\0Drop session";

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

fn assert_silent(socket: &UdpSocket) {
    socket
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut packet = [0; 1024];
    let error = socket
        .recv_from(&mut packet)
        .expect_err("the server must not answer this socket");
    assert!(
        matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ),
        "{error}"
    );
}

fn acknowledge(socket: &UdpSocket, peer: SocketAddr, block: u16) {
    let [high, low] = block.to_be_bytes();
    socket
        .send_to(&[0, 4, high, low], peer)
        .expect("acknowledging TFTP data");
}

fn data_packet(block: u16, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0, 3];
    packet.extend_from_slice(&block.to_be_bytes());
    packet.extend_from_slice(payload);
    packet
}

fn timing(retransmit_interval: Duration) -> Timing {
    Timing {
        request_timeout: Some(Duration::from_secs(3)),
        retransmit_interval,
        ..Timing::STANDARD
    }
}

fn image(len: usize) -> FirmwareImage {
    let bytes = (0..len).map(|index| (index % 251) as u8).collect();
    FirmwareImage::new("test.bin".into(), bytes).unwrap()
}

fn read_request_from(from: SocketAddr, filename: &str) -> Event {
    Event::ReadRequest {
        from,
        filename: filename.into(),
    }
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
    let mut events = Vec::new();

    let (received, client_address) = thread::scope(|scope| {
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
            (received, client.local_addr().unwrap())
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
            .transfer(
                module,
                control_port,
                &image,
                timing(Duration::from_secs(2)),
                &mut |event| events.push(event),
            )
            .unwrap();
        peer.join().unwrap()
    });
    assert_eq!(received, image.bytes());
    assert_eq!(
        events,
        [read_request_from(client_address, "device-request.bin")]
    );
}

#[test]
fn serves_the_loaded_image_for_any_filename_and_mode() {
    let (listener, transfer) = (loopback_socket(), loopback_socket());
    let listener_address = listener.local_addr().unwrap();
    let image = image(47);
    let mut events = Vec::new();

    let client_address = thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let client = loopback_socket();
            client
                .send_to(
                    b"\0\x01other-name.bin\0binary\0blksize\x001024\0",
                    listener_address,
                )
                .unwrap();
            let (packet, transfer) = receive(&client);
            assert_eq!(packet, data_packet(1, image.bytes()));
            acknowledge(&client, transfer, 1);
            client.local_addr().unwrap()
        });
        tftp::serve(
            &listener,
            transfer,
            HOST,
            &image,
            timing(Duration::from_secs(2)),
            &mut |event| events.push(event),
        )
        .unwrap();
        peer.join().unwrap()
    });
    assert_eq!(
        events,
        [read_request_from(client_address, "other-name.bin")]
    );
}

#[test]
fn only_the_selected_ip_can_start_a_read_session() {
    let (listener, transfer, client) = (loopback_socket(), loopback_socket(), loopback_socket());
    let selected = Ipv4Addr::new(192, 0, 2, 20);
    let timing = Timing {
        request_timeout: Some(Duration::from_millis(100)),
        ..Timing::STANDARD
    };
    let mut events = Vec::new();
    client
        .send_to(READ_REQUEST, listener.local_addr().unwrap())
        .unwrap();

    let error = tftp::serve(
        &listener,
        transfer,
        selected,
        &image(47),
        timing,
        &mut |event| {
            events.push(event);
        },
    )
    .unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(events.is_empty(), "unexpected session events {events:?}");
    assert_silent(&client);
}

#[test]
fn accepts_an_ack_from_another_port_but_keeps_sending_to_the_requester() {
    let (listener, transfer) = (loopback_socket(), loopback_socket());
    let listener_address = listener.local_addr().unwrap();
    let transfer_address = transfer.local_addr().unwrap();
    let image = image(512);

    thread::scope(|scope| {
        scope.spawn(|| {
            let client = loopback_socket();
            let other = loopback_socket();
            client.send_to(READ_REQUEST, listener_address).unwrap();
            let (first, sender) = receive(&client);
            assert_eq!(sender, transfer_address);
            assert_ne!(sender, listener_address, "DATA must use the transfer port");
            assert_eq!(first, data_packet(1, image.bytes()));

            // A port change on the selected IP leaves the DATA destination unchanged.
            acknowledge(&other, transfer_address, 1);
            let (terminal, sender) = receive(&client);
            assert_eq!(sender, transfer_address);
            assert_eq!(terminal, data_packet(2, &[]), "empty terminal block");

            // A stale ACK cannot finish the transfer. The timer resends the terminal block.
            acknowledge(&client, transfer_address, 1);
            assert_eq!(receive(&client), (terminal, transfer_address));
            acknowledge(&client, transfer_address, 2);
            assert_silent(&other);
        });
        tftp::serve(
            &listener,
            transfer,
            HOST,
            &image,
            timing(Duration::from_millis(100)),
            &mut |_| {},
        )
        .unwrap();
    });
}

#[test]
fn drops_after_five_timeouts_then_serves_a_fresh_read_request() {
    let (listener, transfer) = (loopback_socket(), loopback_socket());
    let listener_address = listener.local_addr().unwrap();
    let transfer_address = transfer.local_addr().unwrap();
    let image = image(47);
    let mut events = Vec::new();

    let requester = thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let stalled = loopback_socket();
            let early = loopback_socket();
            stalled.send_to(READ_REQUEST, listener_address).unwrap();
            for copy in 1..=5 {
                let packet = receive(&stalled);
                assert_eq!(
                    packet,
                    (data_packet(1, image.bytes()), transfer_address),
                    "DATA copy {copy}"
                );
                if copy == 1 {
                    // Sent during the session, so it is discarded rather than served later.
                    early.send_to(READ_REQUEST, listener_address).unwrap();
                }
            }
            assert_eq!(receive(&stalled), (DROP_SESSION.to_vec(), transfer_address));
            stalled.send_to(READ_REQUEST, listener_address).unwrap();
            let (packet, restarted_address) = receive(&stalled);
            assert_eq!(packet, data_packet(1, image.bytes()));
            assert_ne!(restarted_address, transfer_address);

            // The same requester can have a delayed reply from its earlier session.
            acknowledge(&stalled, transfer_address, 1);
            assert_eq!(
                receive(&stalled),
                (packet, restarted_address),
                "block 1 is still unacknowledged"
            );
            acknowledge(&stalled, restarted_address, 1);
            assert_silent(&early);
            stalled.local_addr().unwrap()
        });
        tftp::serve(
            &listener,
            transfer,
            HOST,
            &image,
            timing(Duration::from_millis(50)),
            &mut |event| events.push(event),
        )
        .unwrap();
        peer.join().unwrap()
    });
    assert_eq!(
        events,
        [
            read_request_from(requester, "device-request.bin"),
            Event::SessionDropped {
                peer: requester,
                block: 1,
                send_error: None,
            },
            read_request_from(requester, "device-request.bin"),
        ]
    );
}

#[test]
fn timeout_budget_spans_the_whole_session_then_listening_can_time_out() {
    let (listener, transfer) = (loopback_socket(), loopback_socket());
    let listener_address = listener.local_addr().unwrap();
    let image = image(600);
    let mut events = Vec::new();
    let timing = Timing {
        request_timeout: Some(Duration::from_millis(300)),
        ..timing(Duration::from_millis(80))
    };

    let (error, client_address) = thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let client = loopback_socket();
            client.send_to(READ_REQUEST, listener_address).unwrap();
            // Timeouts 1 to 3 resend block 1.
            let mut transfer = None;
            for copy in 1..=4 {
                let (packet, sender) = receive(&client);
                assert_eq!(packet, data_packet(1, &image.bytes()[..512]), "copy {copy}");
                transfer = Some(sender);
            }
            let transfer = transfer.unwrap();
            acknowledge(&client, transfer, 1);
            // Timeout 4 resends block 2. Timeout 5 drops the session.
            for copy in 1..=2 {
                assert_eq!(
                    receive(&client),
                    (data_packet(2, &image.bytes()[512..]), transfer),
                    "copy {copy}"
                );
            }
            assert_eq!(receive(&client), (DROP_SESSION.to_vec(), transfer));
            client.local_addr().unwrap()
        });
        let error = tftp::serve(&listener, transfer, HOST, &image, timing, &mut |event| {
            events.push(event);
        })
        .unwrap_err();
        (error, peer.join().unwrap())
    });
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(error.to_string().contains("TFTP read request"), "{error}");
    assert_eq!(
        events,
        [
            read_request_from(client_address, "device-request.bin"),
            Event::SessionDropped {
                peer: client_address,
                block: 2,
                send_error: None,
            },
        ]
    );
}

#[test]
fn ignores_a_read_request_during_an_active_session() {
    let (listener, transfer) = (loopback_socket(), loopback_socket());
    let listener_address = listener.local_addr().unwrap();
    let image = image(600);
    let mut events = Vec::new();

    let client_address = thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let client = loopback_socket();
            let intruder = loopback_socket();
            client.send_to(READ_REQUEST, listener_address).unwrap();
            let (packet, transfer) = receive(&client);
            assert_eq!(packet, data_packet(1, &image.bytes()[..512]));

            intruder.send_to(READ_REQUEST, listener_address).unwrap();
            acknowledge(&client, transfer, 1);
            assert_eq!(
                receive(&client),
                (data_packet(2, &image.bytes()[512..]), transfer)
            );
            acknowledge(&client, transfer, 2);
            assert_silent(&intruder);
            client.local_addr().unwrap()
        });
        tftp::serve(
            &listener,
            transfer,
            HOST,
            &image,
            timing(Duration::from_secs(2)),
            &mut |event| events.push(event),
        )
        .unwrap();
        peer.join().unwrap()
    });
    assert_eq!(
        events,
        [read_request_from(client_address, "device-request.bin")]
    );
}

#[test]
fn an_ack_for_a_later_block_resends_the_current_block() {
    let (listener, transfer) = (loopback_socket(), loopback_socket());
    let listener_address = listener.local_addr().unwrap();
    let image = image(600);

    thread::scope(|scope| {
        scope.spawn(|| {
            let client = loopback_socket();
            client.send_to(READ_REQUEST, listener_address).unwrap();
            let (first, transfer) = receive(&client);
            assert_eq!(first, data_packet(1, &image.bytes()[..512]));

            let sent = Instant::now();
            acknowledge(&client, transfer, 7);
            assert_eq!(receive(&client), (first, transfer));
            assert!(
                sent.elapsed() < Duration::from_secs(1),
                "the resend must answer the ACK, not the 2 s timer"
            );
            acknowledge(&client, transfer, 1);
            assert_eq!(
                receive(&client),
                (data_packet(2, &image.bytes()[512..]), transfer)
            );
            acknowledge(&client, transfer, 2);
        });
        tftp::serve(
            &listener,
            transfer,
            HOST,
            &image,
            timing(Duration::from_secs(2)),
            &mut |_| {},
        )
        .unwrap();
    });
}

#[test]
fn later_acks_cannot_keep_a_stalled_session_alive() {
    let (listener, transfer) = (loopback_socket(), loopback_socket());
    let listener_address = listener.local_addr().unwrap();
    let image = image(47);
    let timing = Timing {
        request_timeout: Some(Duration::from_secs(1)),
        ..timing(Duration::from_millis(100))
    };

    thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let client = loopback_socket();
            client.send_to(READ_REQUEST, listener_address).unwrap();
            for _ in 0..10 {
                let (packet, transfer) = receive(&client);
                if packet == DROP_SESSION {
                    return;
                }
                assert_eq!(packet, data_packet(1, image.bytes()));
                acknowledge(&client, transfer, 2);
            }
            assert_eq!(receive(&client).0, DROP_SESSION);
        });
        let error =
            tftp::serve(&listener, transfer, HOST, &image, timing, &mut |_| {}).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        peer.join().unwrap();
    });
}

#[test]
fn a_peer_error_returns_to_listening() {
    let (listener, transfer) = (loopback_socket(), loopback_socket());
    let listener_address = listener.local_addr().unwrap();
    let image = image(47);
    let mut events = Vec::new();

    let client_address = thread::scope(|scope| {
        let expected = data_packet(1, image.bytes());
        let peer = scope.spawn(move || {
            let client = loopback_socket();
            client.send_to(READ_REQUEST, listener_address).unwrap();
            let (packet, transfer) = receive(&client);
            assert_eq!(packet, expected);
            client
                .send_to(b"\0\x05\0\x02Access violation\0", transfer)
                .unwrap();

            client.send_to(READ_REQUEST, listener_address).unwrap();
            let (packet, restarted_address) = receive(&client);
            assert_eq!(packet, expected);
            assert_ne!(restarted_address, transfer);
            acknowledge(&client, restarted_address, 1);
            client.local_addr().unwrap()
        });
        tftp::serve(
            &listener,
            transfer,
            HOST,
            &image,
            timing(Duration::from_secs(2)),
            &mut |event| events.push(event),
        )
        .unwrap();
        peer.join().unwrap()
    });
    assert_eq!(
        events,
        [
            read_request_from(client_address, "device-request.bin"),
            Event::PeerError {
                from: client_address,
                code: 2,
                message: "Access violation".into(),
            },
            read_request_from(client_address, "device-request.bin"),
        ]
    );
}

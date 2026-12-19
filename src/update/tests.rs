use std::net::{SocketAddr, SocketAddrV4};
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::asix;

#[path = "../../tests/support/impairment.rs"]
mod impairment;
mod session;
#[path = "../../tests/support/strict_client.rs"]
mod strict_client;

use impairment::{Impairment, Observed, Proxy, Reorder, Tally};
use strict_client::{ClientTiming, Fetched, ServerState};

const HOST: Ipv4Addr = Ipv4Addr::LOCALHOST;
const DEVICE_MAC: &str = "00:0E:C6:10:20:30";
const READ_REQUEST: &[u8] = b"\0\x01device-request.bin\0octet\0";
const DROP_SESSION: &[u8] = b"\0\x05\0\0Drop session";

fn loopback_socket() -> UdpSocket {
    loopback_socket_on(HOST)
}

fn loopback_socket_on(address: Ipv4Addr) -> UdpSocket {
    let socket = UdpSocket::bind((address, 0)).expect("binding a loopback test socket");
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("setting the loopback test socket read timeout");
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
        .expect("receiving a datagram at the loopback test peer");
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

    let ((received, client_address), completion) = thread::scope(|scope| {
        let peer = scope.spawn(|| {
            // Linux routes all of 127/8 to loopback without configuring an alias.
            // This models a bootloader requesting from an IP different from discovery.
            let bootloader_ip = if cfg!(target_os = "linux") {
                Ipv4Addr::new(127, 0, 0, 2)
            } else {
                HOST
            };
            let client = loopback_socket_on(bootloader_ip);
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
            assert_silent(&client);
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
        let completion = session
            .transfer(
                module,
                control_port,
                &image,
                timing(Duration::from_secs(2)),
                &mut |event| events.push(event),
            )
            .unwrap();
        (peer.join().unwrap(), completion)
    });
    assert_eq!(received, image.bytes());
    assert_eq!(
        completion,
        TransferCompletion {
            requester: client_address,
            acknowledged_by: client_address,
        }
    );
    assert_eq!(
        events,
        [read_request_from(client_address, "device-request.bin")]
    );
}

/// The largest image one session can carry, worked out here rather than
/// taken from the CLI: block numbers are 16 bits and start at 1, so block
/// 65,535 is the last, and it must be short, at most 511 bytes.
const LARGEST_IMAGE: usize = 65_535 * 512 - 1;

/// Sizes on each side of a block boundary, a generated image matching the size
/// of Ambient Weather's 4.5.8 image `ambient_v4.5.8.bin`, and the largest
/// image one session can carry.
const IMAGE_SIZES: [usize; 8] = [1, 511, 512, 513, 1024, 2048, 370_939, LARGEST_IMAGE];

#[test]
fn serves_every_byte_of_images_at_block_boundaries_and_the_size_limit() {
    for len in IMAGE_SIZES {
        let (listener, transfer) = (loopback_socket(), loopback_socket());
        let listener_address = listener.local_addr().unwrap();
        let image = image(len);
        let (received, last_block, last_len) = thread::scope(|scope| {
            let peer = scope.spawn(|| {
                let client = loopback_socket();
                client.send_to(READ_REQUEST, listener_address).unwrap();
                let mut received = Vec::with_capacity(len);
                let mut expected_block = 1_u16;
                loop {
                    let (packet, transfer) = receive(&client);
                    assert_eq!(packet[..2], [0, 3], "{len} bytes");
                    let block = u16::from_be_bytes([packet[2], packet[3]]);
                    assert_eq!(block, expected_block, "{len} bytes");
                    received.extend_from_slice(&packet[4..]);
                    acknowledge(&client, transfer, block);
                    if packet.len() < 4 + 512 {
                        return (received, block, packet.len() - 4);
                    }
                    expected_block += 1;
                }
            });
            tftp::serve(
                &listener,
                &transfer,
                &image,
                timing(Duration::from_secs(2)),
                &mut |_| {},
            )
            .unwrap();
            peer.join().unwrap()
        });
        assert!(received == image.bytes(), "{len} bytes arrived changed");
        assert_eq!(usize::from(last_block), len / 512 + 1, "{len} bytes");
        assert_eq!(last_len, len % 512, "{len} bytes: the last block's length");
        if len == LARGEST_IMAGE {
            assert_eq!((last_block, last_len), (u16::MAX, 511));
        }
    }
}

#[test]
fn loads_the_largest_image_and_refuses_one_byte_more() {
    assert_eq!(tftp::MAX_IMAGE_LEN, LARGEST_IMAGE);
    let directory = std::env::temp_dir().join(format!("observerip-sizes-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("largest.bin");
    std::fs::write(&path, vec![0x5A; LARGEST_IMAGE]).unwrap();
    let loaded = FirmwareImage::load(&path).expect("the largest image loads");
    assert_eq!(loaded.bytes().len(), LARGEST_IMAGE);
    std::fs::write(&path, vec![0x5A; LARGEST_IMAGE + 1]).unwrap();
    let refused = FirmwareImage::load(&path);
    std::fs::remove_dir_all(&directory).unwrap();
    assert_eq!(
        refused.expect_err("one byte more").kind(),
        io::ErrorKind::InvalidInput
    );
}

/// The resend interval for [`reports_completion_only_after_every_byte_through_an_impaired_link`],
/// scaled down from 2 s.
const SCALED_RESEND: Duration = Duration::from_millis(25);
/// Losses, duplicates, and delays from just past the resend interval to a quarter past it,
/// as 2.05–2.5 s is for the real 2 s.
const SCALED_IMPAIRMENT: Impairment = Impairment {
    loss: 150,
    duplication: 100,
    delay: 200,
    shortest_delay: Duration::from_micros(25_625),
    longest_delay: Duration::from_micros(31_250),
};

/// One read session through an **Impairment proxy**: what `serve` returned and what the
/// client wrote.
#[derive(Debug)]
struct ImpairedRun {
    seed: u64,
    served: io::Result<TransferCompletion>,
    requester: SocketAddr,
    fetched: Fetched,
    observed: Observed,
}

fn serve_through_impairment(image: &FirmwareImage, seed: u64) -> ImpairedRun {
    serve_through_proxy(image, SCALED_IMPAIRMENT, seed, None)
}

fn serve_through_proxy(
    image: &FirmwareImage,
    impairment: Impairment,
    seed: u64,
    reorder: Option<Reorder>,
) -> ImpairedRun {
    let (listener, transfer) = (loopback_socket(), loopback_socket());
    let proxy = Proxy::start_reordering(
        HOST,
        listener.local_addr().unwrap(),
        impairment,
        seed,
        reorder,
    )
    .unwrap();
    let timing = Timing {
        request_timeout: Some(Duration::from_millis(400)),
        retransmit_interval: SCALED_RESEND,
        ..Timing::STANDARD
    };
    let (served, fetched) = thread::scope(|scope| {
        let server = scope.spawn(|| tftp::serve(&listener, &transfer, image, timing, &mut |_| {}));
        let client = loopback_socket();
        let client_timing = ClientTiming {
            resend: SCALED_RESEND * 3 / 2,
            give_up: SCALED_RESEND * 12,
            dally: SCALED_RESEND * 3,
            // The in-process server never exits under the client.
            drain: Duration::ZERO,
        };
        let fetched =
            strict_client::fetch(&client, proxy.request, "image.bin", client_timing, &|| {
                ServerState::Running
            });
        (server.join().unwrap(), fetched.unwrap())
    });
    let requester = proxy.upstream;
    ImpairedRun {
        seed,
        served,
        requester,
        fetched,
        observed: proxy.finish().unwrap(),
    }
}

/// How a run through the proxy may end without a completion: the client
/// gave up, or the updater dropped the session, and then no read request came
/// before the request timeout.
fn assert_expected_failure(run: &ImpairedRun) {
    let seed = run.seed;
    if let Some(error) = &run.fetched.error {
        assert_eq!(error, DROP_SESSION, "seed {seed}");
    }
    if let Err(error) = &run.served {
        assert!(
            error.kind() == io::ErrorKind::TimedOut
                && error.to_string() == "timed out waiting for a TFTP read request",
            "seed {seed}: the updater stopped with {error:?}"
        );
    }
    assert_eq!(
        run.observed.transfer_id_changes, 0,
        "seed {seed}: the updater changed its transfer ID"
    );
}

/// "Transfer complete" is printed only when `serve` returns a completion, so a completion
/// must mean the requester wrote every byte, however the link loses, duplicates, delays, and
/// reorders datagrams.
#[test]
fn reports_completion_only_after_every_byte_through_an_impaired_link() {
    const WORKERS: u64 = 8;
    const SEEDS_PER_WORKER: u64 = 12;
    let image = image(4 * 512 + 100);
    let runs: Vec<ImpairedRun> = thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS)
            .map(|worker| {
                let image = &image;
                scope.spawn(move || {
                    (0..SEEDS_PER_WORKER)
                        .map(|index| {
                            serve_through_impairment(image, worker * SEEDS_PER_WORKER + index)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    let mut tally = Tally::default();
    let mut completed = 0;
    for run in &runs {
        tally += run.observed.tally;
        assert_expected_failure(run);
        let Ok(completion) = &run.served else {
            continue;
        };
        completed += 1;
        let seed = run.seed;
        assert!(
            run.fetched.complete,
            "seed {seed}: completed before the last block arrived"
        );
        assert!(
            run.fetched.bytes == image.bytes(),
            "seed {seed}: completed with changed bytes"
        );
        assert_eq!(completion.requester, run.requester, "seed {seed}");
    }
    let summary = format!("{completed} of {} runs completed; {tally:?}", runs.len());
    assert!(completed * 4 >= runs.len(), "{summary}");
    assert!(
        tally.lost > 0 && tally.duplicated > 0 && tally.delayed > 0,
        "{summary}"
    );
}

/// A copy of a DATA block that arrives after the next block, and a stale ACK
/// that reaches the updater after a newer one, on every run.
#[test]
fn completes_with_every_byte_when_a_block_or_an_ack_arrives_out_of_order() {
    let image = image(4 * 512 + 100);
    for reorder in [Reorder::Data(2), Reorder::Ack(2)] {
        let run = serve_through_proxy(&image, Impairment::NONE, 0, Some(reorder));
        assert_eq!(run.observed.tally.reordered, 1, "{reorder:?}: {run:?}");
        assert_eq!(run.observed.transfer_id_changes, 0, "{reorder:?}");
        let completion = run.served.as_ref().expect("a completion");
        assert_eq!(completion.requester, run.requester, "{reorder:?}");
        assert!(run.fetched.complete, "{reorder:?}");
        assert!(run.fetched.bytes == image.bytes(), "{reorder:?}");
        assert_eq!(run.fetched.error, None, "{reorder:?}");
    }
}

/// The updater has finished only when the requester acknowledges the last
/// block: while that ACK is missing, it keeps resending the block.
#[test]
fn completes_only_when_the_last_block_is_acknowledged() {
    let (listener, transfer) = (loopback_socket(), loopback_socket());
    let listener_address = listener.local_addr().unwrap();
    let image = image(2 * 512 + 7);
    let resend = Duration::from_millis(200);
    thread::scope(|scope| {
        let server =
            scope.spawn(|| tftp::serve(&listener, &transfer, &image, timing(resend), &mut |_| {}));
        let client = loopback_socket();
        client.send_to(READ_REQUEST, listener_address).unwrap();
        let mut received = Vec::new();
        let (last, from) = loop {
            let (packet, from) = receive(&client);
            assert_eq!(packet[..2], [0, 3]);
            received.extend_from_slice(&packet[4..]);
            if packet.len() < 4 + 512 {
                break (packet, from);
            }
            acknowledge(&client, from, u16::from_be_bytes([packet[2], packet[3]]));
        };
        assert_eq!(u16::from_be_bytes([last[2], last[3]]), 3);
        assert!(received == image.bytes(), "the image arrived changed");

        // The client holds every byte, but has not acknowledged the last block.
        thread::sleep(resend / 2);
        assert!(!server.is_finished(), "completed before the last ACK");
        let (resent, resent_from) = receive(&client);
        assert_eq!(resent, last, "the last block, resent");
        assert_eq!(resent_from, from);
        assert!(!server.is_finished(), "completed before the last ACK");

        acknowledge(&client, from, 3);
        let completion = server.join().unwrap().expect("a completion");
        assert_eq!(completion.requester, client.local_addr().unwrap());
        assert_eq!(completion.acknowledged_by, client.local_addr().unwrap());
    });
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
            &transfer,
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
fn accepts_an_ack_from_another_port_but_keeps_sending_to_the_requester() {
    let (listener, transfer) = (loopback_socket(), loopback_socket());
    let listener_address = listener.local_addr().unwrap();
    let transfer_address = transfer.local_addr().unwrap();
    let image = image(512);

    let (completion, (requester, ack_sender)) = thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let client = loopback_socket();
            let other = loopback_socket();
            client.send_to(READ_REQUEST, listener_address).unwrap();
            let (first, sender) = receive(&client);
            assert_eq!(sender, transfer_address);
            assert_ne!(sender, listener_address, "DATA must use the transfer port");
            assert_eq!(first, data_packet(1, image.bytes()));

            // The reply port can change. DATA still goes to the requester.
            acknowledge(&other, transfer_address, 1);
            let (terminal, sender) = receive(&client);
            assert_eq!(sender, transfer_address);
            assert_eq!(terminal, data_packet(2, &[]), "empty terminal block");

            // A stale ACK cannot finish the transfer. The timer resends the terminal block.
            acknowledge(&client, transfer_address, 1);
            assert_eq!(receive(&client), (terminal, transfer_address));
            acknowledge(&other, transfer_address, 2);
            assert_silent(&other);
            (client.local_addr().unwrap(), other.local_addr().unwrap())
        });
        let completion = tftp::serve(
            &listener,
            &transfer,
            &image,
            timing(Duration::from_millis(100)),
            &mut |_| {},
        )
        .unwrap();
        (completion, peer.join().unwrap())
    });
    assert_eq!(
        completion,
        TransferCompletion {
            requester,
            acknowledged_by: ack_sender,
        }
    );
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
            stalled.send_to(READ_REQUEST, listener_address).unwrap();
            for copy in 1..=5 {
                let packet = receive(&stalled);
                assert_eq!(
                    packet,
                    (data_packet(1, image.bytes()), transfer_address),
                    "DATA copy {copy}"
                );
            }
            assert_eq!(receive(&stalled), (DROP_SESSION.to_vec(), transfer_address));

            // `waiting_discards_everything_but_a_read_request_on_port_69` covers an ACK that
            // arrives between sessions. Here the reader threads could reorder it with the RRQ.
            stalled.send_to(READ_REQUEST, listener_address).unwrap();
            assert_eq!(
                receive(&stalled),
                (data_packet(1, image.bytes()), transfer_address),
                "the transfer socket is reused"
            );
            acknowledge(&stalled, transfer_address, 1);
            stalled.local_addr().unwrap()
        });
        tftp::serve(
            &listener,
            &transfer,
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
fn replies_queued_before_a_read_request_do_not_stop_the_update() {
    let (listener, transfer) = (loopback_socket(), loopback_socket());
    let listener_address = listener.local_addr().unwrap();
    let transfer_address = transfer.local_addr().unwrap();
    let image = image(47);

    let (completion, client_address) = thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let client = loopback_socket();
            // More than the 256 queued datagrams that once stopped the update. An ACK for
            // block 0 never matches DATA, so one read after the request is still ignored.
            for _ in 0..300 {
                acknowledge(&client, transfer_address, 0);
            }
            client.send_to(READ_REQUEST, listener_address).unwrap();
            assert_eq!(
                receive(&client),
                (data_packet(1, image.bytes()), transfer_address)
            );
            // On Linux the stale ACKs can still fill the transfer socket's receive buffer,
            // which would drop this one. Port 69 holds only the request.
            acknowledge(&client, listener_address, 1);
            client.local_addr().unwrap()
        });
        let completion = tftp::serve(
            &listener,
            &transfer,
            &image,
            timing(Duration::from_secs(2)),
            &mut |_| {},
        )
        .unwrap();
        (completion, peer.join().unwrap())
    });
    assert_eq!(
        completion,
        TransferCompletion {
            requester: client_address,
            acknowledged_by: client_address,
        }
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
        ..timing(Duration::from_millis(150))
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
        let error = tftp::serve(&listener, &transfer, &image, timing, &mut |event| {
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
    let other_requester = loopback_socket();
    let image = image(600);
    let mut events = Vec::new();

    let client_address = thread::scope(|scope| {
        let peer = scope.spawn(|| {
            let client = loopback_socket();
            client.send_to(READ_REQUEST, listener_address).unwrap();
            let (packet, transfer) = receive(&client);
            assert_eq!(packet, data_packet(1, &image.bytes()[..512]));

            // Acknowledge on port 69, behind the extra request, so the session must read that
            // request before it can send block 2.
            acknowledge(&client, listener_address, 1);
            assert_eq!(
                receive(&client),
                (data_packet(2, &image.bytes()[512..]), transfer)
            );
            acknowledge(&client, transfer, 2);
            assert_silent(&other_requester);
            client.local_addr().unwrap()
        });
        tftp::serve(
            &listener,
            &transfer,
            &image,
            timing(Duration::from_secs(2)),
            &mut |event| {
                if matches!(&event, Event::ReadRequest { .. }) && events.is_empty() {
                    // Send the extra request after admitting the client and before DATA 1.
                    other_requester
                        .send_to(READ_REQUEST, listener_address)
                        .unwrap();
                }
                events.push(event);
            },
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
            &transfer,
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
        let error = tftp::serve(&listener, &transfer, &image, timing, &mut |_| {}).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        peer.join().unwrap();
    });
}

#[test]
fn a_peer_error_on_either_port_stops_the_update() {
    // IP Tools.exe handles an ERROR on port 69 like one on its transfer socket.
    for error_to_port_69 in [false, true] {
        let (listener, transfer) = (loopback_socket(), loopback_socket());
        let listener_address = listener.local_addr().unwrap();
        let image = image(47);
        let mut events = Vec::new();

        let (error, client_address) = thread::scope(|scope| {
            let expected = data_packet(1, image.bytes());
            let peer = scope.spawn(move || {
                let client = loopback_socket();
                client.send_to(READ_REQUEST, listener_address).unwrap();
                let (packet, transfer) = receive(&client);
                assert_eq!(packet, expected);
                let destination = if error_to_port_69 {
                    listener_address
                } else {
                    transfer
                };
                client
                    .send_to(b"\0\x05\0\x02Access violation\0", destination)
                    .unwrap();

                // IP Tools.exe serves no further request after a peer error.
                client.send_to(READ_REQUEST, listener_address).unwrap();
                assert_silent(&client);
                client.local_addr().unwrap()
            });
            let error = tftp::serve(
                &listener,
                &transfer,
                &image,
                timing(Duration::from_secs(2)),
                &mut |event| events.push(event),
            )
            .unwrap_err();
            (error, peer.join().unwrap())
        });
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        assert!(
            error.to_string().contains(&format!(
                "TFTP error 2 from {client_address} (Access violation)"
            )),
            "{error}"
        );
        assert_eq!(
            events,
            [read_request_from(client_address, "device-request.bin")]
        );
    }
}

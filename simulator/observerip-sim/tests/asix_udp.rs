//! What the stock 4.6.2 image does with the ASIX UDP packets that IP Tools and
//! the `observerip` CLI send. The tests put the frames on the module's wire
//! themselves, so they choose the Ethernet and IP destinations. They require
//! OBSERVERIP_FIRMWARE naming the vendor image.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use observerip_sim::net::DEFAULT_LEASE;
use observerip_sim::periph::mac::Delivery;
use smoltcp::wire::EthernetAddress;

#[path = "support/station.rs"]
mod station;
use station::{Datagram, MODULE_MAC, Station};
#[path = "support/stock.rs"]
mod stock;

const SEARCH_PORT: u16 = 25_122;
const SEARCH_REQUEST: &[u8] = b"ASIXXISA\0";

/// The image's Search reply with [`MODULE_MAC`] in MACAR and the default lease,
/// shared with the CLI's tests.
const SEARCH_REPLY: &[u8] = include_bytes!("../../../tests/fixtures/search-reply-4.6.2.bin");

/// How long the module may take to answer a Search.
const ANSWER_LIMIT: Duration = Duration::from_millis(300);

#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn the_image_answers_a_search_with_a_broadcast_to_the_requests_port() {
    let (_, image) = stock::firmware();
    let mut station = Station::boot(&image, MODULE_MAC);
    let module = station.address();
    let router = DEFAULT_LEASE.router;
    let unicast = (EthernetAddress(MODULE_MAC), module);
    let broadcast = (EthernetAddress::BROADCAST, Ipv4Addr::BROADCAST);
    for ((ethernet, ip), port) in [
        (unicast, 25_120),
        (unicast, 40_000),
        (broadcast, 25_120),
        (broadcast, 40_000),
    ] {
        let since = station.now();
        let request = Datagram::frame(
            ethernet,
            SocketAddrV4::new(router, port),
            SocketAddrV4::new(ip, SEARCH_PORT),
            SEARCH_REQUEST,
        );
        assert_eq!(station.inject(&request), Delivery::Accepted);
        station.run_for(ANSWER_LIMIT);
        let replies: Vec<Datagram> = station
            .datagrams_since(since)
            .into_iter()
            .filter(|datagram| datagram.source.port() == SEARCH_PORT)
            .collect();
        let case = format!("a Search to {ip} from port {port}");
        assert_eq!(replies.len(), 1, "{case}: {replies:?}");
        let reply = &replies[0];
        assert_eq!(
            reply.ethernet_destination,
            EthernetAddress::BROADCAST,
            "{case}"
        );
        assert_eq!(
            reply.source,
            SocketAddrV4::new(module, SEARCH_PORT),
            "{case}"
        );
        assert_eq!(
            reply.destination,
            SocketAddrV4::new(Ipv4Addr::BROADCAST, port),
            "{case}: the reply goes to the request's source port"
        );
        assert_eq!(reply.payload, SEARCH_REPLY, "{case}: the fixture's bytes");
    }
}

//! How the stock 4.6.2 image sends its Live Data page over TCP, and what its
//! `HTTP TIMEOUT` countdown does when a client gives up on the first Live Data
//! page after a boot. Each test boots the image in process with the virtual
//! router forwarding a host port to the module's port 80, and reads the host
//! connection itself, on the simulated clock. They require OBSERVERIP_FIRMWARE
//! naming the vendor image. `docs/ObserverIP-Live-Data-Stall-Investigation.md`
//! describes both behaviors.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::rc::Rc;
use std::time::Duration;

use observerip_sim::board::Reset;
use smoltcp::wire::{EthernetFrame, EthernetProtocol, IpProtocol, Ipv4Packet, TcpPacket};

#[path = "support/station.rs"]
mod station;
use station::{Direction, MODULE_MAC, Station};
#[path = "support/stock.rs"]
mod stock;

/// Simulated time a whole Live Data page may take.
const PAGE_LIMIT: Duration = Duration::from_secs(5);

/// The console line the image prints before its `HTTP TIMEOUT` reboot.
const HTTP_TIMEOUT: &str = "HTTP TIMEOUT";

/// Boots the image and forwards a host port to its port 80.
fn boot() -> (Station, SocketAddr) {
    let (_, image) = stock::firmware();
    let mut station = Station::boot(&image, MODULE_MAC);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    station.lan.forward(listener, 80).expect("forward");
    (station, address)
}

/// A host connection through the forward, read between steps of the station.
struct Client {
    stream: TcpStream,
    response: Vec<u8>,
    ended: Option<io::Result<()>>,
    /// When the request went out, on the station's clock.
    started: Duration,
}

impl Client {
    /// Connects and sends a request for `path`.
    fn get(station: &Station, address: SocketAddr, path: &str) -> Self {
        let mut stream = TcpStream::connect(address).expect("connect");
        stream
            .write_all(format!("GET {path} HTTP/1.0\r\n\r\n").as_bytes())
            .expect("request");
        stream.set_nonblocking(true).expect("non-blocking");
        Self {
            stream,
            response: Vec::new(),
            ended: None,
            started: station.now(),
        }
    }

    /// Takes whatever has arrived.
    fn read(&mut self) {
        let mut chunk = [0; 4096];
        while self.ended.is_none() {
            match self.stream.read(&mut chunk) {
                Ok(0) => self.ended = Some(Ok(())),
                Ok(read) => self.response.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => self.ended = Some(Err(error)),
            }
        }
    }

    /// Whether the response holds the end of the page.
    fn whole(&self) -> bool {
        self.response
            .windows(7)
            .any(|window| window.eq_ignore_ascii_case(b"</html>"))
    }

    /// Runs `station` a millisecond at a time, reading after each, until `done`
    /// holds, failing after `limit` of simulated time.
    fn run_until(
        &mut self,
        station: &mut Station,
        limit: Duration,
        mut done: impl FnMut(&Station, &Self) -> bool,
    ) {
        let end = station.now() + limit;
        loop {
            station.run_for(Duration::from_millis(1));
            self.read();
            if done(station, self) {
                return;
            }
            assert!(
                station.now() < end,
                "gave up waiting; {} bytes, ended {:?} {}",
                self.response.len(),
                self.ended,
                station.report()
            );
        }
    }

    /// Reads the response to its end, which must be a close after the whole
    /// page.
    fn read_page(&mut self, station: &mut Station) {
        self.run_until(station, PAGE_LIMIT, |_, client| client.ended.is_some());
        assert!(
            matches!(self.ended, Some(Ok(()))),
            "the module closes the connection: {:?}",
            self.ended
        );
        assert!(
            self.whole(),
            "{} bytes without </html>",
            self.response.len()
        );
    }
}

/// A TCP segment on the wire: its ports, sequence and acknowledgment numbers,
/// flags and payload length.
#[derive(Debug, Clone, Copy)]
struct Segment {
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    syn: bool,
    psh: bool,
    has_ack: bool,
    len: usize,
}

impl Segment {
    fn parse(frame: &[u8]) -> Option<Self> {
        let ethernet = EthernetFrame::new_checked(frame).ok()?;
        (ethernet.ethertype() == EthernetProtocol::Ipv4).then_some(())?;
        let ip = Ipv4Packet::new_checked(ethernet.payload()).ok()?;
        (ip.next_header() == IpProtocol::Tcp).then_some(())?;
        let tcp = TcpPacket::new_checked(ip.payload()).ok()?;
        // smoltcp keeps sequence numbers signed, so read them from the header.
        let header = ip.payload();
        let word = |at: usize| u32::from_be_bytes(header[at..at + 4].try_into().expect("4 bytes"));
        Some(Self {
            src_port: tcp.src_port(),
            dst_port: tcp.dst_port(),
            seq: word(4),
            ack: word(8),
            syn: tcp.syn(),
            psh: tcp.psh(),
            has_ack: tcp.ack(),
            len: tcp.payload().len(),
        })
    }
}

/// How the image sent one page, from the frames on the wire since `since`.
struct Flights {
    /// Flights whose first half the router acknowledged on its own.
    acknowledged_alone: usize,
    /// The lengths of those first halves.
    alone_lengths: Vec<usize>,
    /// Flights whose second half the image sent more than once.
    sent_again: usize,
    /// Flights for which only one of those holds.
    mismatched: Vec<u32>,
}

impl Flights {
    fn of(station: &Station, since: Duration) -> Self {
        let router_port = station
            .received
            .iter()
            .filter(|received| received.at >= since)
            .filter_map(|received| Segment::parse(&received.frame))
            .find(|segment| segment.dst_port == 80 && segment.syn && !segment.has_ack)
            .expect("the router's SYN")
            .src_port;
        // How often the module sent each data segment, by sequence number and
        // length, and whether it carried PSH.
        let mut sends: BTreeMap<(u32, usize), (usize, bool)> = BTreeMap::new();
        for segment in station
            .sent
            .iter()
            .filter(|sent| sent.at >= since)
            .filter_map(|sent| Segment::parse(&sent.frame))
            .filter(|segment| segment.src_port == 80 && segment.dst_port == router_port)
            .filter(|segment| segment.len > 0)
        {
            let entry = sends
                .entry((segment.seq, segment.len))
                .or_insert((0, segment.psh));
            entry.0 += 1;
        }
        let acknowledged: Vec<u32> = station
            .received
            .iter()
            .filter(|received| received.at >= since)
            .filter_map(|received| Segment::parse(&received.frame))
            .filter(|segment| segment.src_port == router_port && segment.has_ack)
            .map(|segment| segment.ack)
            .collect();
        let mut flights = Self {
            acknowledged_alone: 0,
            alone_lengths: Vec::new(),
            sent_again: 0,
            mismatched: Vec::new(),
        };
        // A flight is a segment without PSH followed by one with PSH that
        // starts where it ends.
        for (&(seq, len), &(_, psh)) in &sends {
            let second = seq.wrapping_add(u32::try_from(len).expect("a segment"));
            if psh {
                continue;
            }
            let Some((_, &(count, true))) = sends.range((second, 0)..=(second, usize::MAX)).next()
            else {
                continue;
            };
            let alone = acknowledged.contains(&second);
            let again = count > 1;
            flights.acknowledged_alone += usize::from(alone);
            if alone {
                flights.alone_lengths.push(len);
            }
            flights.sent_again += usize::from(again);
            if alone != again {
                flights.mismatched.push(second);
            }
        }
        flights
    }
}

#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn a_second_half_is_sent_again_exactly_when_its_first_half_was_acknowledged_alone() {
    let (mut station, address) = boot();

    // With smoltcp's 10 ms delay, only three first halves, each of 1,456
    // bytes, get an acknowledgment of their own.
    let since = station.now();
    let mut client = Client::get(&station, address, "/livedata.htm");
    client.read_page(&mut station);
    let delayed = Flights::of(&station, since);
    assert!(delayed.mismatched.is_empty(), "{:?}", delayed.mismatched);
    assert_eq!(delayed.sent_again, 3);
    assert_eq!(delayed.alone_lengths, [1_456; 3]);

    // Acknowledging at once also acknowledges first halves whose second half
    // the image has not finished copying, as in the investigation's runs.
    station.lan.set_router_ack_delay(None);
    let since = station.now();
    let mut client = Client::get(&station, address, "/livedata.htm");
    client.read_page(&mut station);
    let prompt = Flights::of(&station, since);
    assert!(prompt.mismatched.is_empty(), "{:?}", prompt.mismatched);
    assert!(
        (23..=27).contains(&prompt.sent_again),
        "{} second halves sent again",
        prompt.sent_again
    );
    assert_eq!(prompt.sent_again, prompt.acknowledged_alone);
}

/// How a client gives up on a connection.
#[derive(Debug, Clone, Copy)]
enum GiveUp {
    /// Closes it: a FIN.
    Close,
    /// Closes it with a zero linger time: a reset.
    Reset,
}

/// Boots the image and asks for Live Data, the first page after the boot.
/// From 0.2 s after the request until just after the client gives up, the
/// module's frames are lost, so the page stalls. The client gives up `after`
/// its request in the way `how` says. Returns the station, the forward's
/// address and when the client gave up.
fn give_up_on_the_first_page(after: Duration, how: GiveUp) -> (Station, SocketAddr, Duration) {
    let (mut station, address) = boot();
    let losing = Rc::new(Cell::new(false));
    let lose = Rc::clone(&losing);
    station.set_wire_filter(move |direction, frame, _| {
        let from_port_80 = Segment::parse(frame).is_some_and(|segment| segment.src_port == 80);
        !(lose.get() && direction == Direction::FromModule && from_port_80)
    });

    let mut client = Client::get(&station, address, "/livedata.htm");
    let started = client.started;
    client.run_until(&mut station, PAGE_LIMIT, |station, _| {
        station.now() >= started + Duration::from_millis(200)
    });
    losing.set(true);
    client.run_until(&mut station, after, |station, _| {
        station.now() >= started + after
    });
    assert!(
        client.ended.is_none() && !client.whole(),
        "the page stalls: {} bytes, ended {:?}",
        client.response.len(),
        client.ended
    );
    if let GiveUp::Reset = how {
        socket2::SockRef::from(&client.stream)
            .set_linger(Some(Duration::ZERO))
            .expect("linger");
    }
    drop(client);
    let gave_up = station.now();
    station.run_for(Duration::from_millis(100));
    losing.set(false);
    (station, address, gave_up)
}

/// A client that gives up before the countdown reaches 0 stops it for good:
/// a later Live Data page that ends normally doesn't reboot the module.
fn giving_up_early_spares_the_module(after: Duration, how: GiveUp) {
    let (mut station, address, _) = give_up_on_the_first_page(after, how);
    station.run_for(Duration::from_secs(2));
    let mut client = Client::get(&station, address, "/livedata.htm");
    client.read_page(&mut station);
    station.run_for(Duration::from_secs(2));
    assert!(
        !station.console.contains(HTTP_TIMEOUT) && station.resets.is_empty(),
        "{}",
        station.report()
    );
}

/// A client that gives up after the countdown reached 0, 14 to 15 s after the
/// image started sending, ends the connection itself, and the module reboots.
fn giving_up_late_reboots_the_module(how: GiveUp) {
    let after = Duration::from_secs(20);
    let (mut station, _, gave_up) = give_up_on_the_first_page(after, how);
    station.run_until("a reboot", Duration::from_secs(2), |station| {
        !station.resets.is_empty()
    });
    let (at, reset) = station.resets[0];
    assert_eq!(reset, Reset::Reboot, "{}", station.report());
    assert!(
        station.console.contains(HTTP_TIMEOUT),
        "{}",
        station.report()
    );
    let delay = at - gave_up;
    assert!(
        delay < Duration::from_secs(1),
        "rebooted {delay:?} after the client gave up"
    );
}

#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn closing_a_stalled_first_page_after_3_s_cancels_the_reboot() {
    giving_up_early_spares_the_module(Duration::from_secs(3), GiveUp::Close);
}

#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn resetting_a_stalled_first_page_after_10_s_cancels_the_reboot() {
    giving_up_early_spares_the_module(Duration::from_secs(10), GiveUp::Reset);
}

#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn closing_a_stalled_first_page_after_20_s_reboots_the_module() {
    giving_up_late_reboots_the_module(GiveUp::Close);
}

#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn resetting_a_stalled_first_page_after_20_s_reboots_the_module() {
    giving_up_late_reboots_the_module(GiveUp::Reset);
}

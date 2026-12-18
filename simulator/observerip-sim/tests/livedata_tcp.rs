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
use observerip_sim::periph::mac::Delivery;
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

/// The `HTTP TIMEOUT` countdown, one byte of xDATA. When the first Live Data
/// page after a boot starts sending, `0x00f432` sets it to 15. Once a second,
/// `0x0402ad` lowers it while it is above 0 as a signed byte. When a Live Data
/// connection ends, `0x00f371` sets it to [`CANCELLED`] unless it is 0, and
/// prints `HTTP TIMEOUT` and reboots if it is.
const COUNTDOWN: usize = 0x3B16;
/// −1: the countdown stopped for good.
const CANCELLED: u8 = 0xFF;
/// When, after the first Live Data request, a countdown that was never
/// cancelled has reached 0: it reaches 0 14 to 15 s after the page starts
/// sending.
const COUNTDOWN_OVER: Duration = Duration::from_secs(16);

/// The `HTTP TIMEOUT` countdown's value.
fn countdown(station: &Station) -> u8 {
    station.machine.board().xram()[COUNTDOWN]
}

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
    fin: bool,
    rst: bool,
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
            fin: tcp.fin(),
            rst: tcp.rst(),
            psh: tcp.psh(),
            has_ack: tcp.ack(),
            len: tcp.payload().len(),
        })
    }

    /// The sequence number just past its payload.
    fn end(&self) -> u32 {
        self.seq
            .wrapping_add(u32::try_from(self.len).expect("a segment"))
    }
}

/// The port of the first connection the router opened to the module's port 80
/// since `since`, from its SYN.
fn router_port(station: &Station, since: Duration) -> u16 {
    station
        .received
        .iter()
        .filter(|received| received.at >= since)
        .filter_map(|received| Segment::parse(&received.frame))
        .find(|segment| segment.dst_port == 80 && segment.syn && !segment.has_ack)
        .expect("the router's SYN")
        .src_port
}

/// The segments the router sent the module on the connection from `port`
/// since `since`, with when the module's MAC took each: those it paused or
/// dropped are left out.
fn accepted_from_router(
    station: &Station,
    port: u16,
    since: Duration,
) -> impl Iterator<Item = (Duration, Segment)> + '_ {
    station
        .received
        .iter()
        .filter(move |received| received.at >= since && received.delivery == Delivery::Accepted)
        .filter_map(|received| Some((received.at, Segment::parse(&received.frame)?)))
        .filter(move |(_, segment)| segment.src_port == port && segment.dst_port == 80)
}

/// Checks the repeat rule on the first page connection since `since`, and
/// returns, for each segment the image sent again, the length of the first
/// half of its flight.
///
/// The image sends each flight as a first half without PSH and a second half
/// with PSH that starts where the first ends. It sends a second half again
/// once for each acknowledgment the module accepted that covers the first half
/// but not the second, after that acknowledgment, and sends nothing else
/// again. The acknowledgment may come before or after the second half first
/// goes out. Frames the module sent and frames it received in the same poll
/// carry the same time, and the station takes the module's frames first, so
/// an acknowledgment counts only if it came strictly before the repeat.
fn repeats(station: &Station, since: Duration) -> Vec<usize> {
    let port = router_port(station, since);
    // Each sequence number's segment, with when the image sent it.
    let mut sends: BTreeMap<u32, (Segment, Vec<Duration>)> = BTreeMap::new();
    for (at, segment) in station
        .sent
        .iter()
        .filter(|sent| sent.at >= since)
        .filter_map(|sent| Some((sent.at, Segment::parse(&sent.frame)?)))
        .filter(|(_, segment)| segment.src_port == 80 && segment.dst_port == port)
        .filter(|(_, segment)| segment.len > 0)
    {
        let (first, times) = sends.entry(segment.seq).or_insert((segment, Vec::new()));
        assert!(
            (first.len, first.psh) == (segment.len, segment.psh),
            "sequence number {} sent as {first:?} and as {segment:?}",
            segment.seq
        );
        times.push(at);
    }
    let acknowledgments: Vec<(Duration, u32)> = accepted_from_router(station, port, since)
        .filter(|(_, segment)| segment.has_ack)
        .map(|(at, segment)| (at, segment.ack))
        .collect();
    let first_halves: BTreeMap<u32, &Segment> = sends
        .values()
        .filter(|(segment, _)| !segment.psh)
        .map(|(segment, _)| (segment.end(), segment))
        .collect();
    let mut repeats = Vec::new();
    for (segment, times) in sends.values() {
        let Some(first) = first_halves.get(&segment.seq) else {
            assert!(!segment.psh, "second half {segment:?} has no first half");
            let second = sends.get(&segment.end());
            assert!(
                second.is_some_and(|(second, _)| second.psh),
                "first half {segment:?} has no second half"
            );
            assert_eq!(times.len(), 1, "first half {segment:?} sent again");
            continue;
        };
        assert!(segment.psh, "{segment:?} follows {first:?} without PSH");
        let alone: Vec<Duration> = acknowledgments
            .iter()
            .filter(|(_, ack)| *ack == segment.seq)
            .map(|(at, _)| *at)
            .collect();
        let again = &times[1..];
        assert_eq!(
            alone.len(),
            again.len(),
            "{first:?} acknowledged alone at {alone:?}, {segment:?} sent again at {again:?}"
        );
        for (acknowledged, repeated) in alone.iter().zip(again) {
            assert!(
                acknowledged < repeated,
                "{segment:?} sent again at {repeated:?}, before {first:?} was acknowledged alone at {acknowledged:?}"
            );
        }
        repeats.extend(again.iter().map(|_| first.len));
    }
    repeats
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
    assert_eq!(repeats(&station, since), [1_456; 3]);

    // Acknowledging at once also acknowledges first halves whose second half
    // the image has not finished copying, as in the investigation's runs.
    station
        .lan
        .set_router_ack_delay(None)
        .expect("no delay is allowed");
    let since = station.now();
    let mut client = Client::get(&station, address, "/livedata.htm");
    client.read_page(&mut station);
    let prompt = repeats(&station, since);
    assert!(
        (23..=27).contains(&prompt.len()),
        "{} second halves sent again",
        prompt.len()
    );
}

/// How a client gives up on a connection.
#[derive(Debug, Clone, Copy)]
enum GiveUp {
    /// Closes it: a FIN.
    Close,
    /// Closes it with a zero linger time: a reset.
    Reset,
}

/// A client that gave up on a stalled first Live Data page.
struct GaveUp {
    station: Station,
    /// The forward's address on the host.
    address: SocketAddr,
    /// When the client sent its request.
    requested: Duration,
    /// When it gave up.
    at: Duration,
    /// The `HTTP TIMEOUT` countdown just before it gave up.
    countdown_before: u8,
    /// The countdown 100 ms after it gave up, before any other request.
    countdown_after: u8,
}

/// Boots the image and asks for Live Data, the first page after the boot.
/// From 0.2 s after the request, every frame the module sends on that
/// connection is lost, so the page stalls and cannot resume. The client gives
/// up `after` its request in the way `how` says, and the router must pass that
/// on to the module, as a FIN or a reset the module's MAC accepts, within
/// 100 ms.
fn give_up_on_the_first_page(after: Duration, how: GiveUp) -> GaveUp {
    let (mut station, address) = boot();
    let stalled: Rc<Cell<Option<u16>>> = Rc::new(Cell::new(None));
    let lose = Rc::clone(&stalled);
    station.set_wire_filter(move |direction, frame, _| {
        let stalled_segment = Segment::parse(frame)
            .is_some_and(|segment| segment.src_port == 80 && Some(segment.dst_port) == lose.get());
        !(direction == Direction::FromModule && stalled_segment)
    });

    let since = station.now();
    let mut client = Client::get(&station, address, "/livedata.htm");
    let requested = client.started;
    client.run_until(&mut station, PAGE_LIMIT, |station, _| {
        station.now() >= requested + Duration::from_millis(200)
    });
    let port = router_port(&station, since);
    stalled.set(Some(port));
    client.run_until(&mut station, after, |station, _| {
        station.now() >= requested + after
    });
    assert!(
        client.ended.is_none() && !client.whole(),
        "the page stalls: {} bytes, ended {:?}",
        client.response.len(),
        client.ended
    );
    let countdown_before = countdown(&station);
    if let GiveUp::Reset = how {
        socket2::SockRef::from(&client.stream)
            .set_linger(Some(Duration::ZERO))
            .expect("linger");
    }
    drop(client);
    let at = station.now();
    station.run_for(Duration::from_millis(100));

    let ending = accepted_from_router(&station, port, at)
        .map(|(_, segment)| segment)
        .find(|segment| segment.fin || segment.rst);
    let passed_on = match how {
        GiveUp::Close => ending.is_some_and(|segment| segment.fin && !segment.rst),
        GiveUp::Reset => ending.is_some_and(|segment| segment.rst),
    };
    assert!(passed_on, "{how:?} reached the module as {ending:?}");
    GaveUp {
        countdown_after: countdown(&station),
        station,
        address,
        requested,
        at,
        countdown_before,
    }
}

/// A client that gives up while the countdown runs stops it for good, so the
/// module doesn't reboot even when a later Live Data connection ends after the
/// countdown would have reached 0.
fn giving_up_early_spares_the_module(after: Duration, how: GiveUp) {
    let GaveUp {
        mut station,
        address,
        requested,
        countdown_before,
        countdown_after,
        ..
    } = give_up_on_the_first_page(after, how);
    assert!(
        (1..=15).contains(&countdown_before),
        "countdown {countdown_before:#04x} when the client gave up"
    );
    assert_eq!(countdown_after, CANCELLED, "after the client gave up");

    station.run_for((requested + COUNTDOWN_OVER).saturating_sub(station.now()));
    let mut client = Client::get(&station, address, "/livedata.htm");
    client.read_page(&mut station);
    // The image learns that a connection whose page it finished has ended
    // only once the client closes its side too.
    drop(client);
    station.run_for(Duration::from_secs(2));
    assert_eq!(countdown(&station), CANCELLED);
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
    let GaveUp {
        mut station,
        at: gave_up,
        countdown_before,
        ..
    } = give_up_on_the_first_page(after, how);
    assert_eq!(countdown_before, 0, "countdown when the client gave up");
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

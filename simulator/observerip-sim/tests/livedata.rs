//! Boots the stock 4.6.2 image on the virtual LAN and fetches its live data page
//! and the files it loads through a forwarded port, and serves a large request
//! that does not fit before the end of the TOE's receive ring. Two runs pin an
//! open question: after a watchdog reset, with requests in flight or with a
//! connection still closing, the rebooted image answers TCP before it has its
//! lease with a transmit record of length 0, and the run stops there. Requires
//! OBSERVERIP_FIRMWARE naming the vendor image.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use observerip_sim::board::{Board, Fault, Reset, SystemClock};
use observerip_sim::boot::BootRegion;
use observerip_sim::image::FirmwareImage;
use observerip_sim::machine::{Machine, StepError};
use observerip_sim::net::{self, DEFAULT_LEASE, Event, VirtualLan};
use observerip_sim::periph::mac::Delivery;
use observerip_sim::periph::toe::RingEnd;

#[path = "support/scratch.rs"]
mod scratch;
use scratch::ScratchDir;
#[path = "support/stock.rs"]
mod stock;
use stock::firmware;

/// Real time the boot may take: the run keeps to real time, and the image asks
/// for its lease about 6 s after reset.
const BOOT_TIMEOUT: Duration = Duration::from_secs(60);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// A MAC address whose octets differ, so that reading MACAR in the wrong
/// order would show.
const STATION: &str = "02-00-00-0a-0b-0c";

/// A request that fills 5 of the 24 pages of the image's receive ring.
const LARGE_REQUEST: usize = 1200;

/// Large requests the forwarded run serves in a row.
const LARGE_REQUESTS: usize = 10;

/// The image's Buffer Descriptor Page in xDATA, and the offsets of its receive
/// ring pointers there (datasheet Figure 103).
const BDP: usize = 0x5700;
const BDP_RSPP: usize = 0x02;
const BDP_REPP: usize = 0x04;
const BDP_RHPR: usize = 0x06;
const BDP_RTPR: usize = 0x08;

/// Files that livedata.htm loads, with where their bytes are in the firmware file.
const ASSETS: [(&str, usize, usize); 3] = [
    ("/img/1.jpg", 0x05_a000, 3_378),
    ("/axcss0.css", 0x05_ad34, 2_297),
    ("/axjs0.js", 0x05_7dc9, 7_136),
];

/// The console line the image prints once its web server is ready.
const READY: &str = "init_parameter_rf31 OK!";

/// Kills the simulator when the test ends, however it ends.
struct Simulator(Child);

impl Drop for Simulator {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Sends each line `reader` produces to the returned channel.
fn lines(reader: impl std::io::Read + Send + 'static) -> Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    receiver
}

/// Waits for a line that `matches` accepts, failing with what arrived instead.
fn wait_for<T>(
    receiver: &Receiver<String>,
    deadline: Instant,
    what: &str,
    mut matches: impl FnMut(&str) -> Option<T>,
) -> T {
    let mut seen = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining) {
            Ok(line) => {
                if let Some(found) = matches(&line) {
                    return found;
                }
                seen.push(line);
            }
            Err(error) => panic!("no {what} ({error}); got:\n{}", seen.join("\n")),
        }
    }
}

/// Sends a one-line HTTP/1.0 request and reads the response to the close.
fn get(address: SocketAddr, path: &str) -> std::io::Result<Vec<u8>> {
    get_padded(address, path, 0)
}

/// Sends an HTTP/1.0 request padded with a header to at least `len` bytes and
/// reads the response to the close.
fn get_padded(address: SocketAddr, path: &str, len: usize) -> std::io::Result<Vec<u8>> {
    exchange(&mut TcpStream::connect(address)?, path, len)
}

/// Sends the request [`get_padded`] sends on `stream`, and reads the response to
/// the close. The host's side of `stream` stays open.
fn exchange(stream: &mut TcpStream, path: &str, len: usize) -> std::io::Result<Vec<u8>> {
    let mut request = format!("GET {path} HTTP/1.0\r\n");
    let pad = len.saturating_sub(request.len() + "X-Pad: \r\n\r\n".len());
    if pad > 0 {
        request.push_str(&format!("X-Pad: {}\r\n", "x".repeat(pad)));
    }
    request.push_str("\r\n");
    stream.set_read_timeout(Some(RESPONSE_TIMEOUT))?;
    stream.write_all(request.as_bytes())?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    Ok(response)
}

/// The body of a `200 OK` response, or a description of what is wrong with it.
fn body(response: &[u8]) -> Result<&[u8], String> {
    let text = || String::from_utf8_lossy(response).into_owned();
    if !response.starts_with(b"HTTP/1.0 200 OK\r\n") {
        return Err(format!("not 200 OK: {:?}", text()));
    }
    let end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| format!("the headers never ended: {:?}", text()))?;
    Ok(&response[end + 4..])
}

/// The page, if `response` holds the whole Live Data page. The firmware ends a
/// page only by closing the connection, so a page cut short ends before `</html>`.
fn live_data(response: &[u8]) -> Result<String, String> {
    let page = String::from_utf8_lossy(body(response)?).into_owned();
    if !page.trim_end().ends_with("</html>") {
        return Err(format!("the page ended before </html>: {page:?}"));
    }
    if !page.contains("<title>LiveData</title>") || !page.contains(r#"name="CurrTime""#) {
        return Err(format!("not the Live Data page: {page:?}"));
    }
    Ok(page)
}

/// Starts the simulator on the stock image with a forwarded port, and waits for
/// the lease and the web server. Returns the forwarded address.
fn start(directory: &ScratchDir) -> (Simulator, Receiver<String>, Receiver<String>, SocketAddr) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_observerip-sim"))
        .arg("run")
        .arg(firmware().0)
        .arg("--flash-state")
        .arg(directory.path().join("module.flash"))
        .args(["--forward", "127.0.0.1:0:80", "--mac", STATION])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the simulator");
    let console = lines(child.stdout.take().expect("stdout"));
    let diagnostics = lines(child.stderr.take().expect("stderr"));
    let simulator = Simulator(child);
    let deadline = Instant::now() + BOOT_TIMEOUT;

    let address: SocketAddr = wait_for(&diagnostics, deadline, "forwarded port", |line| {
        line.strip_prefix("observerip-sim: forwarding ")?
            .strip_suffix(" to module port 80")?
            .parse()
            .ok()
    });
    let lease = format!("observerip-sim: leased 192.168.0.100 to {STATION}");
    wait_for(&diagnostics, deadline, "DHCP lease", |line| {
        (line == lease).then_some(())
    });
    wait_for(&console, deadline, "HTTP server", |line| {
        line.contains(READY).then_some(())
    });
    (simulator, console, diagnostics, address)
}

/// Fetches the Live Data page, retrying while the web server finishes starting.
fn first_page(address: SocketAddr) -> String {
    let deadline = Instant::now() + BOOT_TIMEOUT;
    loop {
        let result = get(address, "/livedata.htm");
        if let Ok(response) = &result
            && !response.is_empty()
        {
            return live_data(response).unwrap_or_else(|error| panic!("{error}"));
        }
        assert!(
            Instant::now() < deadline,
            "no response before the deadline: {result:?}"
        );
        eprintln!("retrying after {result:?}");
        thread::sleep(Duration::from_millis(500));
    }
}

#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn serves_the_live_data_page_through_a_forwarded_port() {
    let firmware = fs::read(firmware().0).expect("read the firmware");
    let directory = ScratchDir::new("livedata");
    let (_simulator, _console, _diagnostics, address) = start(&directory);
    first_page(address);
    for (path, offset, len) in ASSETS {
        let response = get(address, path).unwrap_or_else(|error| panic!("{path}: {error}"));
        let body = body(&response).unwrap_or_else(|error| panic!("{path}: {error}"));
        assert!(
            body == &firmware[offset..offset + len],
            "{path}: {} bytes differ from the image's {len}",
            body.len()
        );
    }
    for index in 0..LARGE_REQUESTS {
        let response = get_padded(address, "/livedata.htm", LARGE_REQUEST)
            .unwrap_or_else(|error| panic!("large request {index}: {error}"));
        live_data(&response).unwrap_or_else(|error| panic!("large request {index}: {error}"));
    }
}

/// The stock image on a [`Machine`] and a [`VirtualLan`] in this process, kept
/// to real time as the simulator's run keeps it.
struct Station {
    machine: Machine,
    lan: VirtualLan,
    /// The real time that matches simulated time zero.
    epoch: Instant,
    next_poll: u64,
    console: String,
    resets: Vec<Reset>,
    /// Host connections the router has accepted and not yet ended.
    open: BTreeSet<SocketAddr>,
    /// For each host connection the router accepted, how many resets the
    /// machine had applied by then.
    accepted: BTreeMap<SocketAddr, usize>,
    /// The last TCP segment the module's MAC took from the router.
    last_tcp: Option<Vec<u8>>,
    /// RTPR after the last step.
    receive_tail: u16,
    /// Skip records the TOE has written.
    skip_records: usize,
}

impl Station {
    const CLOCK: SystemClock = SystemClock::Mhz100;
    /// Clocks per millisecond of simulated time, the run's LAN poll interval.
    const POLL_CLOCKS: u64 = 100_000;
    const SLACK: Duration = Duration::from_millis(5);

    fn boot(image: &FirmwareImage) -> (Self, SocketAddr) {
        let mut board = Board::new(
            image.flash_contents(&BootRegion::Synthetic.bytes()),
            Self::CLOCK,
        );
        board.set_mac_address([0x02, 0x00, 0x00, 0x0a, 0x0b, 0x0c]);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let mut lan = VirtualLan::new(DEFAULT_LEASE);
        lan.forward(listener, 80).expect("forward");
        let mut station = Self {
            machine: Machine::new(board),
            lan,
            epoch: Instant::now(),
            next_poll: 0,
            console: String::new(),
            resets: Vec::new(),
            open: BTreeSet::new(),
            accepted: BTreeMap::new(),
            last_tcp: None,
            receive_tail: 0,
            skip_records: 0,
        };
        station.run_until("the web server", |station| station.console.contains(READY));
        (station, address)
    }

    fn simulated(&self) -> Duration {
        Duration::from_nanos(self.machine.cpu().clocks() * 1_000_000_000 / Self::CLOCK.hz())
    }

    /// A receive ring pointer in the image's BDP.
    fn bdp_pointer(&self, offset: usize) -> u16 {
        let xram = self.machine.board().xram();
        u16::from_be_bytes([xram[BDP + offset], xram[BDP + offset + 1]])
    }

    /// Counts the skip records among the records the TOE stored since RTPR was at
    /// `receive_tail`, following each record's next-packet pointer to RTPR.
    fn follow_receive_tail(&mut self) {
        let tail = self.bdp_pointer(BDP_RTPR);
        let (start, end) = (self.bdp_pointer(BDP_RSPP), self.bdp_pointer(BDP_REPP));
        let mut page = std::mem::replace(&mut self.receive_tail, tail);
        let ring = start..=end;
        let xram = self.machine.board().xram();
        // At most one lap, so a record left from an earlier lap cannot loop.
        for _ in ring.clone() {
            if page == tail || start >= end || !ring.contains(&page) {
                return;
            }
            let record = &xram[usize::from(page) << 8..][..4];
            let next = u16::from_be_bytes([record[0], record[1]]);
            // A skip record has no length and points at the ring's first page.
            if next == start && record[2..] == [0, 0] {
                self.skip_records += 1;
            }
            page = next;
        }
    }

    fn step(&mut self) -> Result<(), StepError> {
        self.machine.step()?;
        match self.machine.take_reset() {
            // The image sets the ring up again after a reset.
            Some(reset) => {
                self.resets.push(reset);
                self.receive_tail = self.bdp_pointer(BDP_RTPR);
            }
            None => self.follow_receive_tail(),
        }
        let clocks = self.machine.cpu().clocks();
        if clocks < self.next_poll {
            return Ok(());
        }
        self.next_poll = clocks + Self::POLL_CLOCKS;
        let simulated = self.simulated();
        let mut tap = Tap {
            board: self.machine.board_mut(),
            last_tcp: &mut self.last_tcp,
        };
        self.lan.poll(simulated, &mut tap);
        for event in self.lan.take_events() {
            eprintln!("{event}");
            match event {
                Event::Connected { peer, .. } => {
                    self.open.insert(peer);
                    self.accepted.insert(peer, self.resets.len());
                }
                Event::Closed { peer, .. } | Event::Reset { peer, .. } => {
                    self.open.remove(&peer);
                }
                _ => {}
            }
        }
        let output = self.machine.board_mut().uart0_mut().take_output();
        self.console.push_str(&String::from_utf8_lossy(&output));
        let elapsed = self.epoch.elapsed();
        if simulated > elapsed + Self::SLACK {
            thread::sleep(simulated - elapsed);
        } else if elapsed > simulated + Self::SLACK {
            self.epoch = Instant::now() - simulated;
        }
        Ok(())
    }

    /// What happened so far, for a failure message.
    fn report(&self) -> String {
        format!(
            "after {:?}; resets {:?}; console:\n{}",
            self.simulated(),
            self.resets,
            self.console
        )
    }

    /// Runs until `done`, failing after [`BOOT_TIMEOUT`] of real time.
    fn run_until(&mut self, what: &str, done: impl FnMut(&Self) -> bool) {
        self.run_until_by(Instant::now() + BOOT_TIMEOUT, what, done);
    }

    /// Runs until `done`, failing at `deadline`.
    fn run_until_by(&mut self, deadline: Instant, what: &str, mut done: impl FnMut(&Self) -> bool) {
        while !done(self) {
            assert!(Instant::now() < deadline, "no {what} {}", self.report());
            if let Err(error) = self.step() {
                panic!("{error} before {what} {}", self.report());
            }
        }
    }

    /// Fetches `path` from a client thread with a request of at least `len`
    /// bytes, running the station until the client has the whole response.
    fn fetch(
        &mut self,
        address: SocketAddr,
        path: &'static str,
        len: usize,
    ) -> Result<std::io::Result<Vec<u8>>, StepError> {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(get_padded(address, path, len));
        });
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        loop {
            if let Ok(response) = receiver.try_recv() {
                return Ok(response);
            }
            assert!(
                Instant::now() < deadline,
                "no response for {path} {}",
                self.report()
            );
            self.step()?;
        }
    }

    /// Fetches the Live Data page, retrying while the web server finishes
    /// starting.
    fn first_page(&mut self, address: SocketAddr) {
        let deadline = Instant::now() + BOOT_TIMEOUT;
        loop {
            let result = self
                .fetch(address, "/livedata.htm", 0)
                .unwrap_or_else(|error| panic!("{error} {}", self.report()));
            if let Ok(response) = &result
                && !response.is_empty()
            {
                live_data(response).unwrap_or_else(|error| panic!("{error}"));
                return;
            }
            assert!(
                Instant::now() < deadline,
                "no response before the deadline: {result:?}"
            );
        }
    }

    /// Stores one-page frames that the image ignores until its receive ring is
    /// empty with `pages_left` pages from RTPR to the ring's end.
    fn park_receive_ring(&mut self, pages_left: u16) {
        // A broadcast frame with the IEEE 802 local experimental EtherType.
        let mut filler = vec![0xFF; 6];
        filler.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x99, 0x88, 0xB5]);
        filler.resize(60, 0);
        let deadline = Instant::now() + BOOT_TIMEOUT;
        loop {
            self.run_until_by(deadline, "empty receive ring", |station| {
                station.bdp_pointer(BDP_RTPR) == station.bdp_pointer(BDP_RHPR)
            });
            let tail = self.bdp_pointer(BDP_RTPR);
            if self.bdp_pointer(BDP_REPP) + 1 - tail == pages_left {
                return;
            }
            loop {
                match self.machine.board_mut().receive_frame(&filler) {
                    Delivery::Accepted => break,
                    Delivery::Paused => {
                        assert!(
                            Instant::now() < deadline,
                            "the MAC kept pausing the filler frame {}",
                            self.report()
                        );
                        self.step()
                            .unwrap_or_else(|error| panic!("{error} {}", self.report()));
                    }
                    Delivery::Dropped => panic!(
                        "the MAC dropped the filler frame with RTPR {tail:#06x}, RHPR {:#06x} \
                         and REPP {:#06x} {}",
                        self.bdp_pointer(BDP_RHPR),
                        self.bdp_pointer(BDP_REPP),
                        self.report()
                    ),
                }
            }
            self.run_until_by(deadline, "filler frame stored", |station| {
                station.bdp_pointer(BDP_RTPR) != tail
            });
        }
    }
}

/// The module's side of the wire, which notes the last TCP segment it took.
struct Tap<'a> {
    board: &'a mut Board,
    last_tcp: &'a mut Option<Vec<u8>>,
}

impl net::Station for Tap<'_> {
    fn take_transmitted_frames(&mut self) -> Vec<Vec<u8>> {
        self.board.take_transmitted_frames()
    }

    fn receive_frame(&mut self, frame: &[u8]) -> Delivery {
        let delivery = self.board.receive_frame(frame);
        if delivery == Delivery::Accepted && tcp_flags(frame).is_some() {
            *self.last_tcp = Some(frame.to_vec());
        }
        delivery
    }
}

/// The TCP flags of an IPv4 TCP frame, and its destination port.
fn tcp_flags(frame: &[u8]) -> Option<(u8, u16)> {
    if frame.get(12..14)? != [0x08, 0x00] || *frame.get(23)? != 6 {
        return None;
    }
    let tcp = 14 + usize::from(frame.get(14)? & 0x0F) * 4;
    let port = u16::from_be_bytes([*frame.get(tcp + 2)?, *frame.get(tcp + 3)?]);
    Some((*frame.get(tcp + 13)?, port))
}

/// A large request that does not fit before the end of the receive ring. With
/// the default `skip`, the TOE writes a skip record and the page is served whole.
/// With `fault`, the run stops at the same request. The test places the ring
/// with frames of its own, so it does not depend on how many frames a page
/// fetch stores.
#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn a_large_request_at_the_end_of_the_receive_ring() {
    /// Pages left for the connection's first packet, its one-page SYN. The 5-page
    /// request follows it, and up to three other frames, so it does not fit.
    const PAGES_LEFT: u16 = 5;
    let (_, image) = firmware();
    let (mut station, address) = Station::boot(&image);
    station.first_page(address);

    station.park_receive_ring(PAGES_LEFT);
    let skips = station.skip_records;
    let response = station
        .fetch(address, "/livedata.htm", LARGE_REQUEST)
        .unwrap_or_else(|error| panic!("{error} {}", station.report()))
        .unwrap_or_else(|error| panic!("{error}"));
    live_data(&response).unwrap_or_else(|error| panic!("{error}"));
    // Only the request takes more than one page, so only it can need one.
    assert!(
        station.skip_records > skips,
        "no skip record {}",
        station.report()
    );

    station.park_receive_ring(PAGES_LEFT);
    station
        .machine
        .board_mut()
        .set_receive_ring_end(RingEnd::Fault);
    let error = station
        .fetch(address, "/livedata.htm", LARGE_REQUEST)
        .expect_err("the run stops at the request");
    assert!(
        error.to_string().contains("receive packet past REPP"),
        "{error} {}",
        station.report()
    );
}

/// Checks that the run stopped at the open question's transmit record of length
/// 0, one reboot after a watchdog reset, while the image waited for its lease.
fn assert_empty_transmit(station: &Station, error: &StepError) {
    let StepError::Fault {
        fault: Fault::Unmodeled { what, address },
        ..
    } = error
    else {
        panic!("{error} {}", station.report());
    };
    assert_eq!(
        *what,
        "TPBR packet record shorter than an Ethernet header",
        "{}",
        station.report()
    );
    let record = usize::try_from(*address).expect("an xDATA address");
    let xram = station.machine.board().xram();
    let length = u16::from_be_bytes([xram[record + 2], xram[record + 3]]);
    assert_eq!(length, 0, "the record's length {}", station.report());
    assert_eq!(xram[record + 4], 6, "a record for TCP {}", station.report());
    assert_eq!(station.resets, [Reset::Watchdog, Reset::Reboot]);
    let (_, second_boot) = station
        .console
        .rsplit_once("WH2600 Firmware-Version")
        .expect("a boot banner");
    assert!(
        second_boot.contains("DHCP request...") && !second_boot.contains("HTTP init ok."),
        "the stop comes while the rebooted image waits for DHCP {}",
        station.report()
    );
}

/// A watchdog reset in the middle of page requests leads to one software reboot.
/// The router still holds the lease, so it forwards new connections while the
/// rebooted image waits for DHCP. The image answers one with a transmit record of
/// length 0, which the datasheet leaves open, and the run stops there. If the
/// image serves the page again instead, the guide's open question has changed.
#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn a_watchdog_reset_under_load_reboots_then_stops_at_an_empty_transmit() {
    const CLIENTS: usize = 3;
    const SERVED_BEFORE_RESET: usize = 6;
    let (_, image) = firmware();
    let (mut station, address) = Station::boot(&image);

    let stop = Arc::new(AtomicBool::new(false));
    let (served, results) = mpsc::channel();
    let workers: Vec<_> = (0..CLIENTS)
        .map(|_| {
            let stop = Arc::clone(&stop);
            let served = served.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    // The router knows the request by its address once it accepts it.
                    let Ok(mut stream) = TcpStream::connect(address) else {
                        break;
                    };
                    let Ok(peer) = stream.local_addr() else { break };
                    let whole = exchange(&mut stream, "/livedata.htm", 0)
                        .is_ok_and(|page| live_data(&page).is_ok());
                    if served.send((peer, whole)).is_err() {
                        break;
                    }
                }
            })
        })
        .collect();
    drop(served);
    let mut whole = 0;
    station.run_until("pages served under load", |station| {
        whole += results.try_iter().filter(|&(_, page)| page).count();
        whole >= SERVED_BEFORE_RESET && !station.open.is_empty()
    });
    eprintln!(
        "watchdog reset with {} connections open after {whole} pages",
        station.open.len()
    );
    station.machine.reset(Reset::Watchdog);
    station.run_until("reboot", |station| station.resets.len() == 2);
    assert_eq!(station.resets, [Reset::Watchdog, Reset::Reboot]);

    // A page from a connection the router accepted after the reset came from
    // the rebooted image.
    let served_again = |accepted: &BTreeMap<SocketAddr, usize>, (peer, whole)| {
        whole && accepted.get(&peer).is_some_and(|&resets| resets > 0)
    };
    let deadline = Instant::now() + BOOT_TIMEOUT;
    let error = loop {
        assert!(
            Instant::now() < deadline,
            "neither a stop nor a page {}",
            station.report()
        );
        if let Err(error) = station.step() {
            break error;
        }
        assert!(
            !results
                .try_iter()
                .any(|result| served_again(&station.accepted, result)),
            "the image served the page again: update the open question in the guide {}",
            station.report()
        );
    };
    assert_empty_transmit(&station, &error);

    // A client may still hold a page the image sent before it stopped. Closing
    // the LAN ends every read, so each client reports what it got.
    stop.store(true, Ordering::Relaxed);
    let accepted = std::mem::take(&mut station.accepted);
    drop(station);
    for worker in workers {
        worker.join().expect("a client");
    }
    assert!(
        !results
            .try_iter()
            .any(|result| served_again(&accepted, result)),
        "the image served the page again: update the open question in the guide"
    );
}

/// A watchdog reset while the router is still closing a page's connection. The
/// router retransmits its FIN to the rebooted image, which answers it before it
/// has its lease with a transmit record of length 0, as under load, though no
/// new connection arrives.
#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn a_reboot_with_a_connection_still_closing_stops_at_an_empty_transmit() {
    let (_, image) = firmware();
    let (mut station, address) = Station::boot(&image);
    station.first_page(address);

    // A host that has the whole page but keeps its side of the connection open.
    let (sender, receiver) = mpsc::channel();
    let client = thread::spawn(move || -> io::Result<TcpStream> {
        let mut stream = TcpStream::connect(address)?;
        let page = exchange(&mut stream, "/livedata.htm", 0)?;
        let _ = sender.send(page);
        Ok(stream)
    });
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    let page = loop {
        if let Ok(page) = receiver.try_recv() {
            break page;
        }
        assert!(Instant::now() < deadline, "no page {}", station.report());
        station
            .step()
            .unwrap_or_else(|error| panic!("{error} {}", station.report()));
    };
    live_data(&page).unwrap_or_else(|error| panic!("{error}"));
    station.machine.reset(Reset::Watchdog);
    // The host's FIN reaches the router only after the reset.
    drop(client.join().expect("the client").expect("the connection"));

    let deadline = Instant::now() + BOOT_TIMEOUT;
    let error = loop {
        assert!(
            Instant::now() < deadline,
            "no stop: update the open question in the guide {}",
            station.report()
        );
        if let Err(error) = station.step() {
            break error;
        }
    };
    assert_empty_transmit(&station, &error);
    let (flags, port) = station
        .last_tcp
        .as_deref()
        .and_then(tcp_flags)
        .expect("a TCP segment from the router");
    assert!(
        flags & 0x01 != 0 && port == 80,
        "the image's last TCP segment was not the router's FIN: flags {flags:#04x}, port {port}"
    );
}

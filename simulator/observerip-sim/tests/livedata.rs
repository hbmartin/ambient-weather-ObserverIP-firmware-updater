//! Boots the stock 4.6.2 image on the virtual LAN and fetches its live data page
//! and the files it loads through a forwarded port, with requests large enough to
//! reach the end of the TOE's receive ring, and recovers from a watchdog reset
//! with requests in flight. Requires OBSERVERIP_FIRMWARE naming the vendor image.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use observerip_sim::board::{Board, Reset, SystemClock};
use observerip_sim::boot::BootRegion;
use observerip_sim::image::FirmwareImage;
use observerip_sim::machine::{Machine, StepError};
use observerip_sim::net::{DEFAULT_LEASE, Event, VirtualLan};

#[path = "support/scratch.rs"]
mod scratch;
use scratch::ScratchDir;

/// Real time the boot may take: the run keeps to real time, and the image asks
/// for its lease about 6 s after reset.
const BOOT_TIMEOUT: Duration = Duration::from_secs(60);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// A MAC address whose octets differ, so that reading MACAR in the wrong
/// order would show.
const STATION: &str = "02-00-00-0a-0b-0c";

/// A request that fills 5 of the 24 pages of the image's receive ring.
const LARGE_REQUEST: usize = 1200;

/// Large requests to send. A page fetch stores 39 one-page frames in the ring
/// besides the request, so each large one moves the ring by 44 pages, or 4 back.
/// Six in a row land one request in the last four pages, where it does not fit,
/// from any starting position.
const LARGE_REQUESTS: usize = 10;

/// Files that livedata.htm loads, with where their bytes are in the firmware file.
const ASSETS: [(&str, usize, usize); 3] = [
    ("/img/1.jpg", 0x05_a000, 3_378),
    ("/axcss0.css", 0x05_ad34, 2_297),
    ("/axjs0.js", 0x05_7dc9, 7_136),
];

/// The console line the image prints once its web server is ready.
const READY: &str = "init_parameter_rf31 OK!";

fn firmware_path() -> PathBuf {
    env::var_os("OBSERVERIP_FIRMWARE")
        .map(PathBuf::from)
        .expect("set OBSERVERIP_FIRMWARE to the stock 4.6.2 image")
}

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
    let mut request = format!("GET {path} HTTP/1.0\r\n");
    let pad = len.saturating_sub(request.len() + "X-Pad: \r\n\r\n".len());
    if pad > 0 {
        request.push_str(&format!("X-Pad: {}\r\n", "x".repeat(pad)));
    }
    request.push_str("\r\n");
    let mut stream = TcpStream::connect(address)?;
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
fn start(
    directory: &ScratchDir,
    ring_end: &str,
) -> (Simulator, Receiver<String>, Receiver<String>, SocketAddr) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_observerip-sim"))
        .arg("run")
        .arg(firmware_path())
        .arg("--flash-state")
        .arg(directory.path().join(format!("module-{ring_end}.flash")))
        .args(["--forward", "127.0.0.1:0:80", "--mac", STATION])
        .args(["--receive-ring-end", ring_end])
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
    let firmware = fs::read(firmware_path()).expect("read the firmware");
    let directory = ScratchDir::new("livedata");
    let (_simulator, _console, _diagnostics, address) = start(&directory, "skip");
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

/// The same large requests with `--receive-ring-end fault` stop the run, so the
/// test above reaches the end of the receive ring.
#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn large_requests_reach_the_end_of_the_receive_ring() {
    let directory = ScratchDir::new("livedata-fault");
    let (_simulator, _console, diagnostics, address) = start(&directory, "fault");
    first_page(address);
    for _ in 0..LARGE_REQUESTS {
        if get_padded(address, "/livedata.htm", LARGE_REQUEST).is_err() {
            break;
        }
    }
    wait_for(
        &diagnostics,
        Instant::now() + RESPONSE_TIMEOUT,
        "ring end fault",
        |line| line.contains("receive packet past REPP").then_some(()),
    );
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
        };
        station.run_until("the web server", |station| station.console.contains(READY));
        (station, address)
    }

    fn simulated(&self) -> Duration {
        Duration::from_nanos(self.machine.cpu().clocks() * 1_000_000_000 / Self::CLOCK.hz())
    }

    fn step(&mut self) -> Result<(), StepError> {
        self.machine.step()?;
        self.resets.extend(self.machine.take_reset());
        let clocks = self.machine.cpu().clocks();
        if clocks < self.next_poll {
            return Ok(());
        }
        self.next_poll = clocks + Self::POLL_CLOCKS;
        let simulated = self.simulated();
        self.lan.poll(simulated, self.machine.board_mut());
        for event in self.lan.take_events() {
            eprintln!("{event}");
            match event {
                Event::Connected { peer, .. } => {
                    self.open.insert(peer);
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
    fn run_until(&mut self, what: &str, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + BOOT_TIMEOUT;
        while !done(self) {
            assert!(Instant::now() < deadline, "no {what} {}", self.report());
            if let Err(error) = self.step() {
                panic!("{error} before {what} {}", self.report());
            }
        }
    }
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
    let image = FirmwareImage::load(&firmware_path()).expect("firmware image loads");
    let (mut station, address) = Station::boot(&image);

    let stop = Arc::new(AtomicBool::new(false));
    // Set before the reset. A request that saw it set began after the image
    // that served the earlier pages had gone.
    let reset_applied = Arc::new(AtomicBool::new(false));
    let (served, results) = mpsc::channel();
    for _ in 0..CLIENTS {
        let stop = Arc::clone(&stop);
        let reset_applied = Arc::clone(&reset_applied);
        let served = served.clone();
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let after_reset = reset_applied.load(Ordering::Acquire);
                let result = get(address, "/livedata.htm");
                let whole = result.as_deref().is_ok_and(|page| live_data(page).is_ok());
                if served.send((after_reset, whole)).is_err() {
                    break;
                }
            }
        });
    }
    let mut whole = 0;
    station.run_until("pages served under load", |station| {
        whole += results.try_iter().filter(|&(_, page)| page).count();
        whole >= SERVED_BEFORE_RESET && !station.open.is_empty()
    });
    eprintln!(
        "watchdog reset with {} connections open after {whole} pages",
        station.open.len()
    );
    // No LAN poll runs between the store and the reset.
    reset_applied.store(true, Ordering::Release);
    station.machine.reset(Reset::Watchdog);
    station.run_until("reboot", |station| station.resets.len() == 2);
    assert_eq!(station.resets, [Reset::Watchdog, Reset::Reboot]);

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
                .any(|(after_reset, page)| after_reset && page),
            "the image served the page again: update the open question in the guide {}",
            station.report()
        );
    };
    stop.store(true, Ordering::Relaxed);
    assert!(
        error
            .to_string()
            .contains("TPBR packet record shorter than an Ethernet header"),
        "{error} {}",
        station.report()
    );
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

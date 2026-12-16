//! Boots the stock 4.6.2 image on the virtual LAN and fetches its live data page
//! through a forwarded port, with requests large enough to reach the end of the
//! TOE's receive ring. Requires OBSERVERIP_FIRMWARE naming the vendor image.

use std::env;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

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
fn get(address: SocketAddr, path: &str) -> std::io::Result<String> {
    get_padded(address, path, 0)
}

/// Sends an HTTP/1.0 request padded with a header to at least `len` bytes and
/// reads the response to the close.
fn get_padded(address: SocketAddr, path: &str, len: usize) -> std::io::Result<String> {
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
    Ok(String::from_utf8_lossy(&response).into_owned())
}

#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn serves_the_live_data_page_through_a_forwarded_port() {
    let firmware = env::var_os("OBSERVERIP_FIRMWARE")
        .map(PathBuf::from)
        .expect("set OBSERVERIP_FIRMWARE to the stock 4.6.2 image");
    let directory = ScratchDir::new("livedata");
    let mut child = Command::new(env!("CARGO_BIN_EXE_observerip-sim"))
        .arg("run")
        .arg(&firmware)
        .arg("--flash-state")
        .arg(directory.path().join("module.flash"))
        .args(["--forward", "127.0.0.1:0:80", "--mac", STATION])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the simulator");
    let console = lines(child.stdout.take().expect("stdout"));
    let diagnostics = lines(child.stderr.take().expect("stderr"));
    let _simulator = Simulator(child);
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
        line.contains("init_parameter_rf31 OK!").then_some(())
    });

    // The web server opens its port while the image finishes starting up.
    let response = loop {
        match get(address, "/livedata.htm") {
            Ok(response) if !response.is_empty() => break response,
            result if Instant::now() < deadline => {
                eprintln!("retrying after {result:?}");
                thread::sleep(Duration::from_millis(500));
            }
            result => panic!("no response before the deadline: {result:?}"),
        }
    };
    assert!(response.starts_with("HTTP/1.0 200 OK\r\n"), "{response}");
    assert!(response.contains("<title>LiveData</title>"), "{response}");
    assert!(response.contains(r#"name="CurrTime""#), "{response}");

    for index in 0..LARGE_REQUESTS {
        let response = get_padded(address, "/livedata.htm", LARGE_REQUEST)
            .unwrap_or_else(|error| panic!("large request {index}: {error}"));
        assert!(
            response.starts_with("HTTP/1.0 200 OK\r\n"),
            "large request {index}: {response:?}"
        );
    }
}

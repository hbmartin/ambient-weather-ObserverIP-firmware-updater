//! Measures an ObserverIP web server, real or simulated, so that the two can be
//! compared: how long a page takes, which request sizes it answers, and how it
//! holds up under concurrent requests.
//!
//! The probe sends only `GET` requests for one page, which must not carry a query,
//! so it reads the module's state and never changes its settings.

use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs as _};
use std::process::ExitCode;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

const USAGE: &str = "\
Usage:
  observerip-probe timing <URL> [--count N]
  observerip-probe sweep <URL> [--rounds N]
  observerip-probe load <URL> [--max-concurrency N] [--rounds N]

URL is http://HOST[:PORT][/PAGE], where PAGE has no query and defaults to
/livedata.htm. The probe only sends GET requests for PAGE.

timing   fetches PAGE N times (default 10), one at a time, and reports how long
         the first byte and the whole page took.
sweep    fetches PAGE with requests padded to 1 to 5 pages of the module's
         receive ring, in a different order each of N rounds (default 12), and
         reports, for each size, the requests that failed or took more than
         three times the median.
load     fetches PAGE with 1, 2, 4, ... concurrent requests up to N (default 8),
         each level N rounds (default 3), and then checks that PAGE is still
         served. Requests beyond the module's connection limit fail at once
         without stopping it. If PAGE stops being served, the probe stops raising
         the load and waits up to 120 s for PAGE to come back, which a module
         that restarted does.";

/// Request sizes for `sweep`: Ethernet, IPv4 and TCP headers (54 bytes) plus the
/// TOE's 6-byte record header put each in 1 to 5 receive ring pages.
const SWEEP_SIZES: [usize; 5] = [176, 432, 688, 944, 1200];
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(20);
/// Pause between sequential requests.
const INTERVAL: Duration = Duration::from_millis(100);
const RECOVERY_LIMIT: Duration = Duration::from_secs(120);
const RECOVERY_POLL: Duration = Duration::from_secs(1);
const MAX_CONCURRENCY: usize = 16;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("observerip-probe: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    let (command, rest) = args.split_first().ok_or(USAGE)?;
    let (url, options) = rest.split_first().ok_or(USAGE)?;
    let target = Target::parse(url)?;
    let options = Options::parse(options)?;
    println!(
        "target {} ({}) page {}",
        target.host, target.address, target.path
    );
    match command.as_str() {
        "timing" => timing(&target, options.count.unwrap_or(10)),
        "sweep" => sweep(&target, options.rounds.unwrap_or(12)),
        "load" => load(
            &target,
            options.max_concurrency.unwrap_or(8),
            options.rounds.unwrap_or(3),
        ),
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

#[derive(Debug, Default)]
struct Options {
    count: Option<usize>,
    rounds: Option<usize>,
    max_concurrency: Option<usize>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, Box<dyn Error>> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let value: usize = args
                .next()
                .ok_or(USAGE)?
                .parse()
                .map_err(|_| format!("{arg} takes a number"))?;
            if value == 0 {
                return Err(format!("{arg} must be at least 1").into());
            }
            match arg.as_str() {
                "--count" => options.count = Some(value),
                "--rounds" => options.rounds = Some(value),
                "--max-concurrency" if value <= MAX_CONCURRENCY => {
                    options.max_concurrency = Some(value);
                }
                "--max-concurrency" => {
                    return Err(format!("--max-concurrency is at most {MAX_CONCURRENCY}").into());
                }
                _ => return Err(format!("unknown option {arg}\n{USAGE}").into()),
            }
        }
        Ok(options)
    }
}

/// The web server and page to fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    address: SocketAddr,
    host: String,
    path: String,
}

impl Target {
    fn parse(url: &str) -> Result<Self, Box<dyn Error>> {
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| format!("{url}: expected an http:// URL"))?;
        let (authority, path) = match rest.find('/') {
            Some(slash) => rest.split_at(slash),
            None => (rest, "/livedata.htm"),
        };
        if path.contains(['?', '#']) || path.chars().any(char::is_whitespace) {
            return Err(format!("{url}: the page cannot have a query, fragment or spaces").into());
        }
        if authority.is_empty() {
            return Err(format!("{url}: no host").into());
        }
        let with_port = if authority.ends_with(']') || !authority.contains(':') {
            format!("{authority}:80")
        } else {
            authority.to_owned()
        };
        let address = with_port
            .to_socket_addrs()
            .map_err(|error| format!("{url}: {error}"))?
            .next()
            .ok_or_else(|| format!("{url}: the host has no address"))?;
        Ok(Self {
            address,
            host: authority.to_owned(),
            path: path.to_owned(),
        })
    }

    /// A `GET` request for the page, padded with an `X-Pad` header to `len`
    /// bytes when `len` is longer than the unpadded request.
    fn request(&self, len: usize) -> Vec<u8> {
        let mut request = format!(
            "GET {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: observerip-probe\r\n",
            self.path, self.host
        )
        .into_bytes();
        const PAD_HEADER: &[u8] = b"X-Pad: ";
        let unpadded = request.len() + 2;
        let padded_min = unpadded + PAD_HEADER.len() + 3;
        if len >= padded_min {
            request.extend_from_slice(PAD_HEADER);
            request.resize(request.len() + len - padded_min + 1, b'x');
            request.extend_from_slice(b"\r\n");
        }
        request.extend_from_slice(b"\r\n");
        request
    }
}

/// What one request got back.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Served {
        status: u16,
        bytes: usize,
        first_byte: Duration,
        total: Duration,
    },
    Failed {
        error: String,
        elapsed: Duration,
    },
}

impl Outcome {
    fn served_ok(&self) -> Option<Duration> {
        match self {
            Self::Served {
                status: 200, total, ..
            } => Some(*total),
            _ => None,
        }
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Served {
                status,
                bytes,
                first_byte,
                total,
            } => write!(
                f,
                "{status}, {bytes} bytes, first byte {} ms, total {} ms",
                first_byte.as_millis(),
                total.as_millis()
            ),
            Self::Failed { error, elapsed } => {
                write!(f, "failed after {} ms: {error}", elapsed.as_millis())
            }
        }
    }
}

/// Fetches the page with a request of `request_len` bytes and reads the
/// response until the server closes the connection.
fn fetch(target: &Target, request_len: usize) -> Outcome {
    let start = Instant::now();
    let failed = |error: String| Outcome::Failed {
        error,
        elapsed: start.elapsed(),
    };
    let mut stream = match TcpStream::connect_timeout(&target.address, CONNECT_TIMEOUT) {
        Ok(stream) => stream,
        Err(error) => return failed(format!("connect: {error}")),
    };
    let setup = stream
        .set_nodelay(true)
        .and_then(|()| stream.set_read_timeout(Some(READ_TIMEOUT)))
        .and_then(|()| stream.set_write_timeout(Some(READ_TIMEOUT)));
    if let Err(error) = setup {
        return failed(format!("socket: {error}"));
    }
    if let Err(error) = stream.write_all(&target.request(request_len)) {
        return failed(format!("send: {error}"));
    }
    let mut response = Vec::new();
    let mut first_byte = None;
    let mut chunk = [0; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                first_byte.get_or_insert_with(|| start.elapsed());
                response.extend_from_slice(&chunk[..n]);
            }
            Err(error) => {
                return failed(format!("receive after {} bytes: {error}", response.len()));
            }
        }
    }
    let Some(first_byte) = first_byte else {
        return failed("closed without a response".to_owned());
    };
    let Some(status) = status(&response) else {
        return failed("no HTTP status line".to_owned());
    };
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map_or(response.len(), |end| end + 4);
    Outcome::Served {
        status,
        bytes: response.len() - header_end,
        first_byte,
        total: start.elapsed(),
    }
}

/// The status code of an `HTTP/1.x` response.
fn status(response: &[u8]) -> Option<u16> {
    let line = response.strip_prefix(b"HTTP/1.")?;
    let code = line.get(2..5)?;
    if line.get(1) != Some(&b' ') {
        return None;
    }
    std::str::from_utf8(code).ok()?.parse().ok()
}

fn timing(target: &Target, count: usize) {
    let mut outcomes = Vec::with_capacity(count);
    for request in 1..=count {
        let outcome = fetch(target, 0);
        println!("request {request}: {outcome}");
        outcomes.push(outcome);
        thread::sleep(INTERVAL);
    }
    let first_bytes: Vec<Duration> = outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            Outcome::Served {
                status: 200,
                first_byte,
                ..
            } => Some(*first_byte),
            _ => None,
        })
        .collect();
    let totals: Vec<Duration> = outcomes.iter().filter_map(Outcome::served_ok).collect();
    println!("served {}/{count}", totals.len());
    if let (Some(first_byte), Some(total)) = (Spread::of(&first_bytes), Spread::of(&totals)) {
        println!("first byte {first_byte}");
        println!("whole page {total}");
    }
}

fn sweep(target: &Target, rounds: usize) {
    let mut results: Vec<(usize, Outcome)> = Vec::new();
    for round in 1..=rounds {
        for size in round_order(round) {
            let outcome = fetch(target, size);
            println!("round {round}, {size}-byte request: {outcome}");
            results.push((size, outcome));
            thread::sleep(INTERVAL);
        }
    }
    let all: Vec<Duration> = results.iter().filter_map(|(_, o)| o.served_ok()).collect();
    let Some(spread) = Spread::of(&all) else {
        println!("no request was served");
        return;
    };
    let slow = slow_threshold(spread.median);
    println!(
        "median {} ms; slow means over {} ms",
        spread.median.as_millis(),
        slow.as_millis()
    );
    for &size in &SWEEP_SIZES {
        let outcomes: Vec<&Outcome> = results
            .iter()
            .filter(|(s, _)| *s == size)
            .map(|(_, outcome)| outcome)
            .collect();
        let served: Vec<Duration> = outcomes.iter().filter_map(|o| o.served_ok()).collect();
        let slow_count = served.iter().filter(|&&total| total > slow).count();
        let failed = outcomes.len() - served.len();
        let spread = Spread::of(&served).map_or_else(String::new, |spread| format!(", {spread}"));
        println!(
            "{size}-byte requests ({} ring pages): {} served, {slow_count} slow, {failed} failed{spread}",
            ring_pages(size),
            served.len(),
        );
    }
}

/// The sweep sizes in an order that depends on `round`. Every connection moves
/// the module's receive ring by the same number of pages each time, so a fixed
/// order would keep revisiting a few ring positions on a quiet network.
fn round_order(round: usize) -> [usize; 5] {
    let mut order = SWEEP_SIZES;
    // xorshift32, seeded from the round.
    let mut state = u32::try_from(round)
        .unwrap_or(u32::MAX)
        .wrapping_mul(0x9E37_79B9)
        | 1;
    for i in (1..order.len()).rev() {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let j = usize::try_from(state).unwrap_or(0) % (i + 1);
        order.swap(i, j);
    }
    order
}

/// Receive ring pages a request of `len` bytes uses: the TOE's 6-byte record
/// header and 54 bytes of Ethernet, IPv4 and TCP headers come first.
fn ring_pages(len: usize) -> usize {
    (6 + 54 + len).div_ceil(256)
}

/// A request is slow when it takes three times the median, and at least half a
/// second longer: a retransmitted segment, not ordinary variation.
fn slow_threshold(median: Duration) -> Duration {
    (median * 3).max(median + Duration::from_millis(500))
}

fn load(target: &Target, max_concurrency: usize, rounds: usize) {
    let mut concurrency = 1;
    loop {
        let mut outcomes = Vec::new();
        for _ in 0..rounds {
            outcomes.extend(concurrent(target, concurrency));
            thread::sleep(INTERVAL);
        }
        let served: Vec<Duration> = outcomes.iter().filter_map(Outcome::served_ok).collect();
        let spread = Spread::of(&served).map_or_else(String::new, |spread| format!(", {spread}"));
        println!(
            "{concurrency} at once: {}/{} served{spread}",
            served.len(),
            outcomes.len()
        );
        for (error, spread) in failures(&outcomes) {
            println!("  {} failed: {error} ({spread})", spread.count);
        }
        if fetch(target, 0).served_ok().is_none() {
            println!("the page stopped being served");
            recover(target);
            return;
        }
        if concurrency >= max_concurrency {
            return;
        }
        concurrency = (concurrency * 2).min(max_concurrency);
    }
}

/// How many requests failed the same way, and how long they took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FailureSpread {
    count: usize,
    min: Duration,
    max: Duration,
}

impl std::fmt::Display for FailureSpread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "after {} to {} ms",
            self.min.as_millis(),
            self.max.as_millis()
        )
    }
}

/// The failed requests among `outcomes`, grouped by error.
fn failures(outcomes: &[Outcome]) -> BTreeMap<&str, FailureSpread> {
    let mut failures = BTreeMap::new();
    for outcome in outcomes {
        let (error, elapsed) = match outcome {
            Outcome::Failed { error, elapsed } => (error.as_str(), *elapsed),
            Outcome::Served { .. } if outcome.served_ok().is_none() => {
                ("not 200 OK", Duration::ZERO)
            }
            Outcome::Served { .. } => continue,
        };
        failures
            .entry(error)
            .and_modify(|spread: &mut FailureSpread| {
                spread.count += 1;
                spread.min = spread.min.min(elapsed);
                spread.max = spread.max.max(elapsed);
            })
            .or_insert(FailureSpread {
                count: 1,
                min: elapsed,
                max: elapsed,
            });
    }
    failures
}

/// Fetches the page `count` times at once.
fn concurrent(target: &Target, count: usize) -> Vec<Outcome> {
    let barrier = Arc::new(Barrier::new(count));
    let workers: Vec<_> = (0..count)
        .map(|_| {
            let target = target.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                fetch(&target, 0)
            })
        })
        .collect();
    workers
        .into_iter()
        .map(|worker| {
            worker.join().unwrap_or_else(|_| Outcome::Failed {
                error: "worker panicked".to_owned(),
                elapsed: Duration::ZERO,
            })
        })
        .collect()
}

/// Polls the page once a second until it is served again.
fn recover(target: &Target) {
    let start = Instant::now();
    while start.elapsed() < RECOVERY_LIMIT {
        if fetch(target, 0).served_ok().is_some() {
            println!(
                "served again {} s after the failures",
                start.elapsed().as_secs()
            );
            return;
        }
        thread::sleep(RECOVERY_POLL);
    }
    println!(
        "still not served {} s after the failures",
        RECOVERY_LIMIT.as_secs()
    );
}

/// Minimum, median and maximum of some durations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Spread {
    min: Duration,
    median: Duration,
    max: Duration,
}

impl Spread {
    fn of(durations: &[Duration]) -> Option<Self> {
        let mut sorted = durations.to_vec();
        sorted.sort_unstable();
        Some(Self {
            min: *sorted.first()?,
            median: sorted[sorted.len() / 2],
            max: *sorted.last()?,
        })
    }
}

impl std::fmt::Display for Spread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "min {} ms, median {} ms, max {} ms",
            self.min.as_millis(),
            self.median.as_millis(),
            self.max.as_millis()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn urls_name_one_page_without_a_query() {
        let target = Target::parse("http://127.0.0.1:8080").expect("URL");
        assert_eq!(target.address, "127.0.0.1:8080".parse().expect("address"));
        assert_eq!(target.path, "/livedata.htm");
        let target = Target::parse("http://127.0.0.1/station.htm").expect("URL");
        assert_eq!(target.address.port(), 80);
        assert_eq!(target.path, "/station.htm");
        for invalid in [
            "https://127.0.0.1/",
            "http:///livedata.htm",
            "http://127.0.0.1/bscsetting.htm?x=1",
            "http://127.0.0.1/a#b",
            "http://127.0.0.1/a b",
        ] {
            assert!(Target::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn padded_requests_have_the_requested_length() {
        let target = Target::parse("http://127.0.0.1:8080").expect("URL");
        let unpadded = target.request(0);
        assert!(unpadded.ends_with(b"\r\n\r\n"));
        for len in [unpadded.len() + 12, 432, 1200] {
            let request = target.request(len);
            assert_eq!(request.len(), len);
            assert!(request.ends_with(b"xx\r\n\r\n"));
        }
        // Too short to pad: the request keeps its natural length.
        assert_eq!(target.request(unpadded.len() + 1), unpadded);
        let mut order = round_order(3);
        assert_ne!(order, round_order(4));
        order.sort_unstable();
        assert_eq!(order, SWEEP_SIZES);
        assert_eq!(ring_pages(176), 1);
        assert_eq!(ring_pages(1200), 5);
    }

    #[test]
    fn fetch_reports_status_body_and_failures() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request = [0; 2048];
            let len = stream.read(&mut request).expect("request");
            assert!(request[..len].starts_with(b"GET /livedata.htm HTTP/1.0\r\n"));
            stream
                .write_all(b"HTTP/1.0 200 OK\r\nContent-Type: text/html\r\n\r\n<html></html>")
                .expect("response");
        });
        let target = Target::parse(&format!("http://{address}")).expect("URL");
        let outcome = fetch(&target, 300);
        server.join().expect("server");
        assert!(
            matches!(
                outcome,
                Outcome::Served {
                    status: 200,
                    bytes: 13,
                    ..
                }
            ),
            "{outcome:?}"
        );

        // Nothing listens on the port any more.
        assert!(matches!(fetch(&target, 0), Outcome::Failed { .. }));
        assert_eq!(status(b"HTTP/1.1 404 Not Found\r\n"), Some(404));
        assert_eq!(status(b"SSH-2.0"), None);
    }

    #[test]
    fn failures_group_by_error() {
        let failed = |error: &str, ms| Outcome::Failed {
            error: error.to_owned(),
            elapsed: Duration::from_millis(ms),
        };
        let served = |status| Outcome::Served {
            status,
            bytes: 1,
            first_byte: Duration::ZERO,
            total: Duration::ZERO,
        };
        let outcomes = [
            failed("reset", 120),
            served(200),
            failed("reset", 110),
            failed("timeout", 20_000),
            served(404),
        ];
        let failures = failures(&outcomes);
        assert_eq!(failures.len(), 3);
        let reset = failures["reset"];
        assert_eq!(
            (reset.count, reset.min, reset.max),
            (2, Duration::from_millis(110), Duration::from_millis(120))
        );
        assert_eq!(failures["not 200 OK"].count, 1);
    }

    #[test]
    fn slow_means_well_past_the_median() {
        assert_eq!(
            slow_threshold(Duration::from_millis(100)),
            Duration::from_millis(600)
        );
        assert_eq!(
            slow_threshold(Duration::from_secs(1)),
            Duration::from_secs(3)
        );
        let spread = Spread::of(&[3, 1, 2].map(Duration::from_millis)).expect("spread");
        assert_eq!(spread.median, Duration::from_millis(2));
        assert_eq!(Spread::of(&[]), None);
    }
}

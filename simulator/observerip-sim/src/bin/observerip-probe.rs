//! Measures an ObserverIP web server, real or simulated, so that the two can be
//! compared: how long a page takes, which request sizes it answers, and how it
//! holds up under concurrent requests.
//!
//! The probe sends only `GET` requests for one page, which must not carry a query,
//! so it reads the module's state and never changes its settings.

use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::io::{self, Read as _, Write as _};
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

A request counts as served only with a complete response: the end of its
headers, exactly the body bytes a Content-Length gives, an HTML page that ends
in </html>, and for /livedata.htm the Live Data title. Each request gets 30 s
from connecting to its last byte.

timing   fetches PAGE N times (default 10, at most 10000), one at a time, and
         reports how long the first byte and the whole page took.
sweep    fetches PAGE with requests of 176, 432, 688, 944 and 1200 bytes, in a
         different order each of N rounds (default 12, at most 10000), and
         reports, for each size, the requests that failed or took more than
         three times the median. With the usual Ethernet, IPv4 and TCP headers,
         a request in one segment fills about 1 to 5 pages of the module's
         receive ring; the probe cannot see the frames, so that is an estimate.
load     checks that PAGE is served, then fetches it with 1, 2, 4, ...
         concurrent requests up to N (default 8, at most 16), each level N
         rounds (default 3, at most 10000), and then checks that PAGE is still
         served. Requests beyond the module's connection limit fail at once
         without stopping it. If PAGE stops being served, the probe stops raising
         the load and waits up to 120 s for PAGE to come back, which a module
         that restarted does.";

/// Request sizes for `sweep`: Ethernet, IPv4 and TCP headers (54 bytes) plus the
/// TOE's 6-byte record header put each in 1 to 5 receive ring pages.
const SWEEP_SIZES: [usize; 5] = [176, 432, 688, 944, 1200];
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The most time one request may take, from connecting to its last byte.
const FETCH_LIMIT: Duration = Duration::from_secs(30);
/// Pause between sequential requests.
const INTERVAL: Duration = Duration::from_millis(100);
const RECOVERY_LIMIT: Duration = Duration::from_secs(120);
const RECOVERY_POLL: Duration = Duration::from_secs(1);
const MAX_CONCURRENCY: usize = 16;
/// The most requests `--count` and `--rounds` ask for.
const MAX_SAMPLES: usize = 10_000;
/// The page whose title the probe checks, and the title.
const LIVE_DATA: (&str, &str) = ("/livedata.htm", "<title>LiveData</title>");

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
    let options = Options::parse(command, options)?;
    let target = Target::parse(url)?;
    println!(
        "target {} ({}) page {}",
        target.host, target.address, target.path
    );
    match command.as_str() {
        "timing" => timing(&target, options.count.unwrap_or(10)),
        "sweep" => sweep(&target, options.rounds.unwrap_or(12))?,
        "load" => load(
            &target,
            options.max_concurrency.unwrap_or(8),
            options.rounds.unwrap_or(3),
        )?,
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
    /// Parses the options of `command`, which takes only its own.
    fn parse(command: &str, args: &[String]) -> Result<Self, Box<dyn Error>> {
        let allowed: &[&str] = match command {
            "timing" => &["--count"],
            "sweep" => &["--rounds"],
            "load" => &["--max-concurrency", "--rounds"],
            _ => return Err(USAGE.into()),
        };
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if !allowed.contains(&arg.as_str()) {
                return Err(format!("{command} does not take {arg}\n{USAGE}").into());
            }
            let value: usize = args
                .next()
                .ok_or(USAGE)?
                .parse()
                .map_err(|_| format!("{arg} takes a number"))?;
            let most = if arg == "--max-concurrency" {
                MAX_CONCURRENCY
            } else {
                MAX_SAMPLES
            };
            if !(1..=most).contains(&value) {
                return Err(format!("{arg} takes 1 to {most}").into());
            }
            let slot = match arg.as_str() {
                "--count" => &mut options.count,
                "--rounds" => &mut options.rounds,
                _ => &mut options.max_concurrency,
            };
            *slot = Some(value);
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

    /// A `GET` request for the page.
    fn request(&self) -> Vec<u8> {
        format!(
            "GET {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: observerip-probe\r\n\r\n",
            self.path, self.host
        )
        .into_bytes()
    }

    /// A `GET` request for the page, padded with an `X-Pad` header to exactly
    /// `len` bytes.
    fn padded_request(&self, len: usize) -> Result<Vec<u8>, String> {
        const PAD_HEADER: &[u8] = b"X-Pad: ";
        let mut request = self.request();
        let unpadded = request.len();
        if len == unpadded {
            return Ok(request);
        }
        let shortest = unpadded + PAD_HEADER.len() + 2;
        if len < shortest {
            return Err(format!(
                "a request for {}{} takes {unpadded} bytes, and padding it takes at least \
                 {shortest}, so it cannot be {len} bytes: use a shorter host or page",
                self.host, self.path
            ));
        }
        request.truncate(unpadded - 2);
        request.extend_from_slice(PAD_HEADER);
        request.resize(request.len() + len - shortest, b'x');
        request.extend_from_slice(b"\r\n\r\n");
        assert_eq!(request.len(), len, "padding is exact");
        Ok(request)
    }

    /// What a served page must contain to be the page asked for.
    fn marker(&self) -> Option<&'static str> {
        (self.path == LIVE_DATA.0).then_some(LIVE_DATA.1)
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

/// Sends `request` and reads the response until the server closes the
/// connection, giving up at `deadline`.
fn fetch(target: &Target, request: &[u8], deadline: Instant) -> Outcome {
    let start = Instant::now();
    let failed = |error: String| Outcome::Failed {
        error,
        elapsed: start.elapsed(),
    };
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    };
    let Some(left) = remaining() else {
        return failed("no time left to connect".to_owned());
    };
    let mut stream = match TcpStream::connect_timeout(&target.address, left.min(CONNECT_TIMEOUT)) {
        Ok(stream) => stream,
        Err(error) => return failed(format!("connect: {error}")),
    };
    let _ = stream.set_nodelay(true);
    let sent = remaining()
        .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
        .and_then(|left| stream.set_write_timeout(Some(left)))
        .and_then(|()| stream.write_all(request));
    if let Err(error) = sent {
        return failed(format!("send: {error}"));
    }
    let mut response = Vec::new();
    let mut first_byte = None;
    let mut chunk = [0; 4096];
    loop {
        let read = remaining()
            .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
            .and_then(|left| stream.set_read_timeout(Some(left)))
            .and_then(|()| stream.read(&mut chunk));
        match read {
            Ok(0) => break,
            Ok(n) => {
                first_byte.get_or_insert_with(|| start.elapsed());
                response.extend_from_slice(&chunk[..n]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return failed(format!("receive after {} bytes: {error}", response.len()));
            }
        }
    }
    let Some(first_byte) = first_byte else {
        return failed("closed without a response".to_owned());
    };
    match complete_response(&response, target.marker()) {
        Ok((status, bytes)) => Outcome::Served {
            status,
            bytes,
            first_byte,
            total: start.elapsed(),
        },
        Err(error) => failed(error),
    }
}

/// The status and body length of a whole response, or what is wrong with it. A
/// `Content-Length` gives the body's exact length (RFC 9112 §6.3). The firmware
/// ends an HTML page only by closing the connection, so an HTML body must end
/// in `</html>` whether or not it has a length. A page with a `marker` is HTML
/// whatever its declared type, and must contain the marker.
fn complete_response(response: &[u8], marker: Option<&str>) -> Result<(u16, usize), String> {
    let status = status(response).ok_or("no HTTP status line")?;
    let header_end = find(response, b"\r\n\r\n")
        .ok_or_else(|| format!("the headers never ended ({} bytes)", response.len()))?
        + 4;
    let (headers, body) = response.split_at(header_end);
    let headers = String::from_utf8_lossy(headers);
    if let Some(length) = header(&headers, "content-length") {
        let length: usize = length
            .parse()
            .map_err(|_| format!("unreadable Content-Length {length}"))?;
        if body.len() < length {
            return Err(format!(
                "the body ended after {} of its {length} bytes",
                body.len()
            ));
        }
        if body.len() > length {
            return Err(format!(
                "{} bytes followed the {length}-byte body",
                body.len() - length
            ));
        }
    }
    let html = marker.is_some() || header(&headers, "content-type").is_some_and(is_html);
    if status == 200
        && html
        && !body
            .trim_ascii_end()
            .to_ascii_lowercase()
            .ends_with(b"</html>")
    {
        return Err(format!(
            "the HTML ended after {} bytes, before </html>",
            body.len()
        ));
    }
    if status == 200
        && let Some(marker) = marker
        && find(body, marker.as_bytes()).is_none()
    {
        return Err(format!("the page has no {marker}"));
    }
    Ok((status, body.len()))
}

/// Whether a `Content-Type` value is HTML: its media type, without parameters,
/// is `text/html` in any case (RFC 9110 §8.3.1).
fn is_html(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("text/html"))
}

/// The value of the first header called `name`, ignoring case.
fn header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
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
    let get = target.request();
    for request in 1..=count {
        let outcome = fetch(target, &get, Instant::now() + FETCH_LIMIT);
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

fn sweep(target: &Target, rounds: usize) -> Result<(), Box<dyn Error>> {
    let requests: BTreeMap<usize, Vec<u8>> = SWEEP_SIZES
        .iter()
        .map(|&size| Ok((size, target.padded_request(size)?)))
        .collect::<Result<_, String>>()?;
    let mut results: Vec<(usize, Outcome)> = Vec::new();
    for round in 1..=rounds {
        for size in round_order(round) {
            let outcome = fetch(target, &requests[&size], Instant::now() + FETCH_LIMIT);
            println!("round {round}, {size}-byte request: {outcome}");
            results.push((size, outcome));
            thread::sleep(INTERVAL);
        }
    }
    let all: Vec<Duration> = results.iter().filter_map(|(_, o)| o.served_ok()).collect();
    let Some(spread) = Spread::of(&all) else {
        println!("no request was served");
        return Ok(());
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
            "{size}-byte requests (about {} ring pages): {} served, {slow_count} slow, {failed} failed{spread}",
            ring_pages(size),
            served.len(),
        );
    }
    Ok(())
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

/// Receive ring pages a request of `len` bytes uses if it arrives in one segment
/// with 54 bytes of Ethernet, IPv4 and TCP headers, after the TOE's 6-byte
/// record header. TCP options and segmentation can change it.
fn ring_pages(len: usize) -> usize {
    (6 + 54 + len).div_ceil(256)
}

/// A request is slow when it takes three times the median, and at least half a
/// second longer: a retransmitted segment, not ordinary variation.
fn slow_threshold(median: Duration) -> Duration {
    (median * 3).max(median + Duration::from_millis(500))
}

fn load(target: &Target, max_concurrency: usize, rounds: usize) -> Result<(), Box<dyn Error>> {
    let get = target.request();
    let baseline = fetch(target, &get, Instant::now() + FETCH_LIMIT);
    if baseline.served_ok().is_none() {
        return Err(format!("{} is not served before any load: {baseline}", target.path).into());
    }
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
        if fetch(target, &get, Instant::now() + FETCH_LIMIT)
            .served_ok()
            .is_none()
        {
            println!("the page stopped being served");
            recover(target);
            return Ok(());
        }
        if concurrency >= max_concurrency {
            return Ok(());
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

/// The failed requests among `outcomes`, grouped by error or HTTP status.
fn failures(outcomes: &[Outcome]) -> BTreeMap<String, FailureSpread> {
    let mut failures = BTreeMap::new();
    for outcome in outcomes {
        let (error, elapsed) = match outcome {
            Outcome::Failed { error, elapsed } => (error.clone(), *elapsed),
            Outcome::Served { status, total, .. } if *status != 200 => {
                (format!("HTTP {status}"), *total)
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
                fetch(&target, &target.request(), Instant::now() + FETCH_LIMIT)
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

/// Polls the page once a second until it is served again, for at most
/// [`RECOVERY_LIMIT`] in all.
fn recover(target: &Target) {
    let start = Instant::now();
    let deadline = start + RECOVERY_LIMIT;
    let get = target.request();
    loop {
        let fetch_deadline = (Instant::now() + FETCH_LIMIT).min(deadline);
        if fetch(target, &get, fetch_deadline).served_ok().is_some() {
            println!(
                "served again {} s after the failures",
                start.elapsed().as_secs()
            );
            return;
        }
        match deadline.checked_duration_since(Instant::now()) {
            Some(left) if !left.is_zero() => thread::sleep(RECOVERY_POLL.min(left)),
            _ => break,
        }
    }
    println!(
        "still not served {} s after the failures",
        start.elapsed().as_secs()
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
    fn padded_requests_have_exactly_the_requested_length() {
        let target = Target::parse("http://127.0.0.1:8080").expect("URL");
        let unpadded = target.request();
        assert!(unpadded.ends_with(b"\r\n\r\n"));
        assert_eq!(target.padded_request(unpadded.len()), Ok(unpadded.clone()));
        for len in [unpadded.len() + 9, unpadded.len() + 12]
            .into_iter()
            .chain(SWEEP_SIZES)
        {
            let request = target.padded_request(len).expect("pads");
            assert_eq!(request.len(), len);
            assert!(request.ends_with(b"\r\n\r\n"));
            assert!(find(&request, b"\r\nX-Pad: ").is_some());
        }
        for len in [unpadded.len() - 1, unpadded.len() + 1, unpadded.len() + 8] {
            assert!(target.padded_request(len).is_err(), "{len} bytes");
        }
        let long = format!("http://127.0.0.1:8080/{}.htm", "x".repeat(200));
        let error = Target::parse(&long)
            .expect("URL")
            .padded_request(SWEEP_SIZES[0])
            .expect_err("too long for 176 bytes");
        assert!(error.contains("shorter host or page"), "{error}");
        let mut order = round_order(3);
        assert_ne!(order, round_order(4));
        order.sort_unstable();
        assert_eq!(order, SWEEP_SIZES);
        assert_eq!(ring_pages(176), 1);
        assert_eq!(ring_pages(1200), 5);
    }

    /// A server that answers one connection with `response`, sent in `pieces`
    /// with `pause` between them, then closes.
    fn serve(response: &'static [u8], pieces: usize, pause: Duration) -> Target {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request = [0; 2048];
            let len = stream.read(&mut request).expect("request");
            assert!(request[..len].starts_with(b"GET /livedata.htm HTTP/1.0\r\n"));
            for piece in response.chunks(response.len().div_ceil(pieces)) {
                if stream.write_all(piece).is_err() {
                    return;
                }
                thread::sleep(pause);
            }
        });
        Target::parse(&format!("http://{address}")).expect("URL")
    }

    fn fetch_from(response: &'static [u8]) -> Outcome {
        let target = serve(response, 1, Duration::ZERO);
        fetch(&target, &target.request(), Instant::now() + FETCH_LIMIT)
    }

    const PAGE: &[u8] = b"HTTP/1.0 200 OK\r\nContent-Type: text/html\r\n\r\n\
        <html><title>LiveData</title></html>\r\n";

    #[test]
    fn only_complete_responses_count_as_served() {
        let outcome = fetch_from(PAGE);
        assert!(
            matches!(
                outcome,
                Outcome::Served {
                    status: 200,
                    bytes: 38,
                    ..
                }
            ),
            "{outcome:?}"
        );
        let sized = b"HTTP/1.0 200 OK\r\nContent-Length: 30\r\n\r\n<title>LiveData</title></html>";
        assert!(fetch_from(sized).served_ok().is_some());
        for (response, error) in [
            (&b"HTTP/1.0 200 OK\r\n"[..], "headers never ended"),
            (
                b"HTTP/1.0 200 OK\r\nContent-Length: 100\r\n\r\na",
                "after 1 of its 100 bytes",
            ),
            (
                b"HTTP/1.0 200 OK\r\nContent-Type: text/html\r\n\r\n<html><title>LiveData",
                "before </html>",
            ),
            (
                b"HTTP/1.0 200 OK\r\nContent-Type: text/html\r\n\r\n<html>Resource</html>",
                "no <title>LiveData</title>",
            ),
        ] {
            match fetch_from(response) {
                Outcome::Failed { error: got, .. } => assert!(got.contains(error), "{got}"),
                served => panic!("{served:?} for {response:?}"),
            }
        }
        let not_found = fetch_from(b"HTTP/1.0 404 Not Found\r\n\r\n");
        assert!(matches!(not_found, Outcome::Served { status: 404, .. }));

        // Nothing listens on the port any more.
        let target = serve(PAGE, 1, Duration::ZERO);
        fetch(&target, &target.request(), Instant::now() + FETCH_LIMIT);
        assert!(matches!(
            fetch(&target, &target.request(), Instant::now() + FETCH_LIMIT),
            Outcome::Failed { .. }
        ));
        assert_eq!(status(b"HTTP/1.1 404 Not Found\r\n"), Some(404));
        assert_eq!(status(b"SSH-2.0"), None);
    }

    #[test]
    fn a_content_length_bounds_the_body_and_html_still_needs_its_end() {
        let marker = target_marker();
        for (response, error) in [
            (
                &b"HTTP/1.0 200 OK\r\nContent-Type: text/html\r\nContent-Length: 0\r\n\r\n\
                   <html><title>LiveData</title></html>"[..],
                "36 bytes followed the 0-byte body",
            ),
            (
                b"HTTP/1.0 200 OK\r\nContent-Type: text/html\r\nContent-Length: 29\r\n\r\n\
                  <html><title>LiveData</title>",
                "before </html>",
            ),
        ] {
            match complete_response(response, marker) {
                Err(got) => assert!(got.contains(error), "{got}"),
                Ok(served) => panic!("{served:?} for {response:?}"),
            }
        }
        let page = b"HTTP/1.0 200 OK\r\nContent-Type: text/html\r\nContent-Length: 36\r\n\r\n\
                     <html><title>LiveData</title></html>";
        assert_eq!(complete_response(page, marker), Ok((200, 36)));
        let asset = b"HTTP/1.0 200 OK\r\nContent-Type: text/css\r\nContent-Length: 11\r\n\r\n\
                      p{margin:0}";
        assert_eq!(complete_response(asset, None), Ok((200, 11)));
    }

    #[test]
    fn html_is_known_by_its_media_type_in_any_case_or_by_the_page() {
        for (response, marker) in [
            (
                &b"HTTP/1.0 200 OK\r\nContent-Type: Text/HTML; charset=utf-8\r\n\r\n\
                   <html><title>LiveData</title>"[..],
                None,
            ),
            (
                b"HTTP/1.0 200 OK\r\nContent-Length: 23\r\n\r\n<title>LiveData</title>",
                target_marker(),
            ),
        ] {
            match complete_response(response, marker) {
                Err(got) => assert!(got.contains("before </html>"), "{got}"),
                Ok(served) => panic!("{served:?} for {response:?}"),
            }
        }
        let other = b"HTTP/1.0 200 OK\r\nContent-Type: text/htmlx\r\n\r\n<html>";
        assert_eq!(complete_response(other, None), Ok((200, 6)));
    }

    /// The marker a request for the default page checks.
    fn target_marker() -> Option<&'static str> {
        Target::parse("http://127.0.0.1:8080")
            .expect("URL")
            .marker()
    }

    #[test]
    fn a_slowly_arriving_response_stops_at_the_deadline() {
        let target = serve(PAGE, PAGE.len(), Duration::from_millis(50));
        let start = Instant::now();
        let outcome = fetch(
            &target,
            &target.request(),
            start + Duration::from_millis(300),
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
        let late = fetch(&target, &target.request(), start);
        assert!(
            matches!(&late, Outcome::Failed { error, .. } if error.contains("no time left")),
            "{late:?}"
        );
    }

    #[test]
    fn options_belong_to_their_command_and_have_limits() {
        let args = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
        let options = Options::parse("load", &args(&["--rounds", "2", "--max-concurrency", "4"]))
            .expect("load options");
        assert_eq!(
            (options.rounds, options.max_concurrency),
            (Some(2), Some(4))
        );
        for (command, list) in [
            ("timing", &["--rounds", "2"][..]),
            ("sweep", &["--count", "2"]),
            ("load", &["--count", "2"]),
            ("timing", &["--count", "0"]),
            ("timing", &["--count", "18446744073709551615"]),
            ("load", &["--max-concurrency", "17"]),
            ("other", &[]),
        ] {
            assert!(
                Options::parse(command, &args(list)).is_err(),
                "{command} {list:?}"
            );
        }
        let most = MAX_SAMPLES.to_string();
        assert!(Options::parse("timing", &args(&["--count", &most])).is_ok());
    }

    #[test]
    fn failures_group_by_error_or_status() {
        let failed = |error: &str, ms| Outcome::Failed {
            error: error.to_owned(),
            elapsed: Duration::from_millis(ms),
        };
        let served = |status, ms| Outcome::Served {
            status,
            bytes: 1,
            first_byte: Duration::ZERO,
            total: Duration::from_millis(ms),
        };
        let outcomes = [
            failed("reset", 120),
            served(200, 5),
            failed("reset", 110),
            failed("timeout", 20_000),
            served(404, 7),
        ];
        let failures = failures(&outcomes);
        assert_eq!(failures.len(), 3);
        let reset = failures["reset"];
        assert_eq!(
            (reset.count, reset.min, reset.max),
            (2, Duration::from_millis(110), Duration::from_millis(120))
        );
        let not_found = failures["HTTP 404"];
        assert_eq!(
            (not_found.count, not_found.max),
            (1, Duration::from_millis(7))
        );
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

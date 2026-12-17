//! The `observerip` binary against a **Loopback test peer**, over real UDP on
//! the CLI's fixed ports, checking what it prints and its exit status.
//!
//! The peer listens on 127.0.0.1 unless `scripts/netns-run.sh` sets the
//! `OBSERVERIP_NETNS_*` variables, which put the CLI in a network namespace of
//! its own behind a veth link. The tests share the fixed ports, so they take
//! turns. Tests that serve an image bind UDP 69, which needs root or that
//! script, and are ignored otherwise.

#[path = "support/test_peer.rs"]
mod test_peer;

use std::env;
use std::fs;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use test_peer::{Module, Report, Script, TestPeer};

const TARGET_MAC: &str = "00:0E:C6:10:20:30";
const TARGET: [u8; 6] = [0x00, 0x0E, 0xC6, 0x10, 0x20, 0x30];
const OTHER_MAC: &str = "00:0E:C6:10:20:31";
const OTHER: [u8; 6] = [0x00, 0x0E, 0xC6, 0x10, 0x20, 0x31];
/// An address only printed, never sent to (RFC 5737 documentation range).
const ELSEWHERE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 77);
const IMAGE_NAME: &str = "test-image.bin";
/// Three full blocks and a short one.
const IMAGE_LEN: usize = 3 * 512 + 100;
const CLI_LIMIT: Duration = Duration::from_secs(60);
const TFTP_PORT: u16 = 69;
const GUIDANCE: &str = "Confirm the requester is the module you selected before pressing its reset button. After it restarts, run observerip discover and check the firmware version in its web interface.\n";

/// Where the peer and the CLI are, and how to start the CLI.
struct Network {
    /// The address the peer advertises for its modules and takes requests on.
    peer: Ipv4Addr,
    /// The address the peer hears Searches on.
    search_bind: Ipv4Addr,
    /// The CLI's `--host-ip`.
    host: Ipv4Addr,
    /// The CLI's `--broadcast`.
    broadcast: Ipv4Addr,
    /// A command the CLI runs under, such as `nsenter`.
    wrapper: Vec<String>,
}

fn network() -> Network {
    let address = |name: &str| {
        env::var(name)
            .unwrap_or_else(|_| panic!("scripts/netns-run.sh sets {name}"))
            .parse()
            .unwrap_or_else(|error| panic!("{name}: {error}"))
    };
    match env::var("OBSERVERIP_NETNS_WRAPPER") {
        Ok(wrapper) => Network {
            peer: address("OBSERVERIP_NETNS_PEER"),
            search_bind: Ipv4Addr::UNSPECIFIED,
            host: address("OBSERVERIP_NETNS_HOST_IP"),
            broadcast: address("OBSERVERIP_NETNS_BROADCAST"),
            wrapper: wrapper.split_whitespace().map(String::from).collect(),
        },
        Err(_) => Network {
            peer: Ipv4Addr::LOCALHOST,
            search_bind: Ipv4Addr::LOCALHOST,
            host: Ipv4Addr::LOCALHOST,
            broadcast: Ipv4Addr::LOCALHOST,
            wrapper: Vec::new(),
        },
    }
}

/// Serializes the tests that use the CLI's fixed ports.
fn take_turn() -> MutexGuard<'static, ()> {
    static PORTS: Mutex<()> = Mutex::new(());
    PORTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Fails with instructions unless this process may bind UDP 69 on `host`.
/// Under `scripts/netns-run.sh` the CLI runs as root in its namespace.
fn require_tftp_port(network: &Network) {
    if !network.wrapper.is_empty() {
        return;
    }
    if let Err(error) = UdpSocket::bind((network.host, TFTP_PORT)) {
        panic!(
            "binding {}:{TFTP_PORT} failed ({error}). The update tests serve TFTP on \
             UDP 69: on Linux run them under scripts/netns-run.sh, elsewhere as root",
            network.host
        );
    }
}

fn module(mac: [u8; 6], address: Ipv4Addr, name: &'static str) -> Module {
    Module { mac, address, name }
}

/// Runs the CLI with `args`, failing if it runs past [`CLI_LIMIT`].
fn observerip(network: &Network, args: &[&str]) -> Output {
    let binary = env!("CARGO_BIN_EXE_observerip");
    let mut command = match network.wrapper.split_first() {
        Some((program, wrapper_args)) => {
            let mut command = Command::new(program);
            command.args(wrapper_args).arg(binary);
            command
        }
        None => Command::new(binary),
    };
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("starting observerip");
    let deadline = Instant::now() + CLI_LIMIT;
    while child.try_wait().expect("waiting for observerip").is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let output = child.wait_with_output().expect("observerip output");
            panic!("observerip {args:?} ran past {CLI_LIMIT:?}: {output:?}");
        }
        thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("observerip output")
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).expect("UTF-8 output")
}

#[track_caller]
fn assert_output(output: &Output, code: i32, stdout: &str, stderr: &str) {
    let report = format!("{output:?}");
    assert_eq!(text(&output.stdout), stdout, "{report}");
    assert_eq!(text(&output.stderr), stderr, "{report}");
    assert_eq!(output.status.code(), Some(code), "{report}");
}

/// Runs `observerip discover` against a peer with `modules`.
fn discover(network: &Network, modules: Vec<Module>) -> (Output, Report) {
    let peer = TestPeer::start(
        network.search_bind,
        network.peer,
        network.host,
        modules,
        Script::Fetch,
    )
    .expect("starting the test peer");
    let broadcast = network.broadcast.to_string();
    let output = observerip(network, &["discover", "--broadcast", &broadcast]);
    (output, peer.finish().expect("the test peer"))
}

/// Runs `observerip update` for [`TARGET_MAC`] against a peer with `modules`,
/// serving a generated image.
fn update(network: &Network, modules: Vec<Module>, script: Script) -> (Output, Report, Vec<u8>) {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cli-tests");
    fs::create_dir_all(&directory).expect("image directory");
    let image: Vec<u8> = (0..IMAGE_LEN).map(|index| (index % 251) as u8).collect();
    let path = directory.join(IMAGE_NAME);
    fs::write(&path, &image).expect("writing the image");
    let peer = TestPeer::start(
        network.search_bind,
        network.peer,
        network.host,
        modules,
        script,
    )
    .expect("starting the test peer");
    let (host, broadcast) = (network.host.to_string(), network.broadcast.to_string());
    let output = observerip(
        network,
        &[
            "update",
            "--host-ip",
            &host,
            "--mac",
            TARGET_MAC,
            "--broadcast",
            &broadcast,
            path.to_str().expect("UTF-8 path"),
        ],
    );
    (output, peer.finish().expect("the test peer"), image)
}

/// The Upgrade request the CLI should send for a module named `name`.
fn upgrade_request(network: &Network, name: &str) -> Vec<u8> {
    let mut request = vec![0; 164];
    request[..9].copy_from_slice(b"ASIXXISA\x05");
    request[0x0A..0x0A + name.len()].copy_from_slice(name.as_bytes());
    request[0x1A..0x20].copy_from_slice(&TARGET);
    request[0x20..0x24].copy_from_slice(&network.host.octets());
    request[0x24..0x24 + IMAGE_NAME.len()].copy_from_slice(IMAGE_NAME.as_bytes());
    request
}

fn requesting(network: &Network) -> String {
    format!(
        "Requesting update for {TARGET_MAC} at {}. Waiting for the first TFTP read request on {}:{TFTP_PORT}. Press Ctrl-C to stop.\n",
        network.peer, network.host
    )
}

fn read_request(from: SocketAddr) -> String {
    format!("Received a read request from {from} for \"peer-request.bin\".\n")
}

fn completed(requester: SocketAddr) -> String {
    format!(
        "Transfer complete for TFTP requester {requester}. Final acknowledgment from {requester}.\n{GUIDANCE}"
    )
}

#[test]
fn prints_help_and_version_and_rejects_bad_arguments() {
    let network = network();
    let help = observerip(&network, &[]);
    assert!(
        text(&help.stdout)
            .starts_with("Update firmware on an original Ambient Weather ObserverIP module.\n"),
        "{help:?}"
    );
    assert_eq!(help.status.code(), Some(0));
    assert_output(
        &observerip(&network, &["--version"]),
        0,
        &format!("observerip {}\n", env!("CARGO_PKG_VERSION")),
        "",
    );
    assert_output(
        &observerip(&network, &["flash"]),
        2,
        "",
        "unknown command \"flash\"\nRun observerip --help for usage.\n",
    );
    assert_output(
        &observerip(&network, &["update", "--mac", TARGET_MAC, "image.bin"]),
        2,
        "",
        "update requires --host-ip IPV4\nRun observerip --help for usage.\n",
    );
}

#[test]
fn discover_lists_each_module_once_in_mac_order() {
    let network = network();
    let _turn = take_turn();
    let (output, report) = discover(
        &network,
        vec![
            module(OTHER, ELSEWHERE, ""),
            module(TARGET, network.peer, "Backyard"),
        ],
    );
    assert_output(
        &output,
        0,
        &format!(
            "{TARGET_MAC}\t{}\tBackyard\n{OTHER_MAC}\t{ELSEWHERE}\t\n",
            network.peer
        ),
        "",
    );
    assert_eq!(report.searches, 3, "the CLI sends three Searches");
}

#[test]
fn discover_says_so_when_no_module_answers() {
    let network = network();
    let _turn = take_turn();
    let (output, report) = discover(&network, Vec::new());
    assert_output(&output, 0, "No ObserverIP modules responded.\n", "");
    assert_eq!(report.searches, 3);
}

#[test]
fn discover_shows_every_address_a_module_advertises() {
    let network = network();
    let _turn = take_turn();
    let (output, _) = discover(
        &network,
        vec![
            module(TARGET, network.peer, "Backyard"),
            module(TARGET, ELSEWHERE, "Backyard"),
        ],
    );
    assert_output(
        &output,
        0,
        &format!(
            "{TARGET_MAC}\t{}\tBackyard\talso advertised {ELSEWHERE}\n",
            network.peer
        ),
        "",
    );
}

#[test]
fn update_fails_when_the_module_does_not_answer() {
    let network = network();
    let _turn = take_turn();
    let (output, report, _) = update(
        &network,
        vec![module(OTHER, network.peer, "")],
        Script::Fetch,
    );
    assert_output(
        &output,
        1,
        "",
        &format!("no ObserverIP module responded for MAC {TARGET_MAC}\n"),
    );
    assert!(report.upgrade.is_none());
}

#[test]
fn update_refuses_an_address_two_modules_advertise() {
    let network = network();
    let _turn = take_turn();
    let (output, report, _) = update(
        &network,
        vec![
            module(TARGET, network.peer, "Backyard"),
            module(OTHER, network.peer, ""),
        ],
        Script::Fetch,
    );
    assert_output(
        &output,
        1,
        "",
        &format!(
            "MAC {TARGET_MAC} and MAC {OTHER_MAC} both advertised {}\n",
            network.peer
        ),
    );
    assert!(report.upgrade.is_none());
}

#[test]
#[ignore = "binds UDP 69: run as root, or on Linux under scripts/netns-run.sh"]
fn update_serves_every_byte_to_the_module_that_asks() {
    let network = network();
    let _turn = take_turn();
    require_tftp_port(&network);
    let (output, report, image) = update(
        &network,
        vec![
            module(OTHER, ELSEWHERE, ""),
            module(TARGET, network.peer, "Backyard"),
        ],
        Script::Fetch,
    );
    let (request, source) = report.upgrade.clone().expect("an Upgrade request");
    assert_eq!(request, upgrade_request(&network, "Backyard"));
    assert_eq!(source, SocketAddr::from((network.host, 25_125)));
    let [(requester, ref received)] = report.sessions[..] else {
        panic!("one session: {report:?}");
    };
    assert!(*received == image, "the image arrived changed");
    assert_output(
        &output,
        0,
        &completed(requester),
        &format!("{}{}", requesting(&network), read_request(requester)),
    );
}

#[test]
#[ignore = "binds UDP 69: run as root, or on Linux under scripts/netns-run.sh"]
fn update_stops_when_the_module_aborts_the_transfer() {
    let network = network();
    let _turn = take_turn();
    require_tftp_port(&network);
    let (output, report, _) = update(
        &network,
        vec![module(TARGET, network.peer, "Backyard")],
        Script::Abort {
            block: 2,
            code: 3,
            message: "Disk full",
        },
    );
    let [(requester, _)] = report.sessions[..] else {
        panic!("one session: {report:?}");
    };
    assert_output(
        &output,
        1,
        "",
        &format!(
            "{}{}Received TFTP error 3 from {requester} (Disk full). The transfer stopped. Keep the module powered and run the update again.\n",
            requesting(&network),
            read_request(requester)
        ),
    );
}

#[test]
#[ignore = "binds UDP 69: run as root, or on Linux under scripts/netns-run.sh"]
fn update_drops_a_stalled_session_then_serves_a_fresh_read_request() {
    let network = network();
    let _turn = take_turn();
    require_tftp_port(&network);
    let (output, report, image) = update(
        &network,
        vec![module(TARGET, network.peer, "Backyard")],
        Script::Stall { block: 2 },
    );
    let [(stalled, ref partial), (fresh, ref received)] = report.sessions[..] else {
        panic!("two sessions: {report:?}");
    };
    assert_eq!(partial[..], image[..512]);
    assert!(*received == image, "the image arrived changed");
    assert_eq!(report.stalled_copies, 5, "block 2 and four resends");
    assert_eq!(
        report.drop_error.as_deref(),
        Some(&b"\0\x05\0\0Drop session"[..])
    );
    assert_output(
        &output,
        0,
        &completed(fresh),
        &format!(
            "{}{}Dropped the TFTP session with {stalled}. No accepted acknowledgment for block 2. Keep the module powered. Waiting for a new read request (Ctrl-C to stop).\n{}",
            requesting(&network),
            read_request(stalled),
            read_request(fresh)
        ),
    );
}

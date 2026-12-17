//! A **Loopback test peer** that the real `observerip` binary talks to over UDP:
//! it answers Searches for scripted modules, takes the Upgrade request, then
//! fetches the image over TFTP the way the script says.
//!
//! Once told to stop, the peer still takes what already reached its sockets,
//! so that a test sees an Upgrade request sent just before the CLI exited.
//! Dropping the peer waits for its threads, which closes its sockets.

use std::fs::{self, File};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::impairment::{Impairment, Observed, Proxy};
use crate::strict_client::{self, ClientTiming};

/// The 4.6.2 image's Search reply, which the peer fills in for each module.
const SEARCH_REPLY: &[u8] = include_bytes!("../fixtures/search-reply-4.6.2.bin");
const SEARCH_REQUEST: &[u8] = b"ASIXXISA\0";
const SEARCH_PORT: u16 = 25_122;
const UPGRADE_PORT: u16 = 25_124;
const TFTP_PORT: u16 = 69;
const BLOCK_SIZE: usize = 512;
/// How often the peer's threads look up from a socket to see if they should stop.
const POLL: Duration = Duration::from_millis(50);
/// How long the peer waits for the CLI at each step.
const STEP_LIMIT: Duration = Duration::from_secs(30);

/// A module the peer answers Searches for.
#[derive(Clone, Copy, Debug)]
pub struct Module {
    pub mac: [u8; 6],
    pub address: Ipv4Addr,
    pub name: &'static str,
}

impl Module {
    fn search_reply(&self) -> Vec<u8> {
        let mut reply = SEARCH_REPLY.to_vec();
        reply[0x0A..0x1A].fill(0);
        reply[0x0A..0x0A + self.name.len()].copy_from_slice(self.name.as_bytes());
        reply[0x1A..0x20].copy_from_slice(&self.mac);
        reply[0x22..0x26].copy_from_slice(&self.address.octets());
        reply
    }
}

/// Where the peer sends its Search replies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchReplies {
    /// To the Search's source.
    Unicast,
    /// To 255.255.255.255 at the Search's source port, as the 4.6.2 image
    /// does, from `address`:0 (the peer's address on the veth link). Only for
    /// an isolated network namespace: elsewhere it would reach the LAN.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    LimitedBroadcast { address: Ipv4Addr },
}

/// What the peer does with the image once it has the Upgrade request.
#[derive(Clone, Debug)]
pub enum Script {
    /// Fetch the whole image, acknowledging each block once.
    Fetch,
    /// Answer DATA `block` with a TFTP ERROR.
    Abort {
        block: u16,
        code: u16,
        message: &'static str,
    },
    /// Stop acknowledging at DATA `block`. Once the updater drops the session,
    /// fetch the whole image with a fresh read request from another port.
    Stall { block: u16 },
    /// Fetch with a strict client through an **Impairment proxy**, starting a
    /// fresh session through a fresh proxy after each one that fails, up to
    /// `sessions` in all.
    Impaired {
        impairment: Impairment,
        seed: u64,
        timing: ClientTiming,
        sessions: usize,
    },
    /// Run a TFTP client: `sh -c COMMAND sh HOST PORT OUTPUT` in `directory`,
    /// where OUTPUT is a file name in it. With `relay`, the client talks to a
    /// recording relay in front of the updater; otherwise to the updater's
    /// port 69. The whole process group is killed after `limit`.
    Client {
        command: String,
        directory: PathBuf,
        relay: bool,
        limit: Duration,
    },
}

/// Why a session of [`Script::Impaired`] ended without the updater's
/// completion, as the peer chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// The strict client heard nothing for its give-up time.
    GaveUp,
    /// The updater sent its Drop session ERROR.
    Dropped,
}

/// One read session.
#[derive(Debug)]
pub struct Session {
    /// The requester the updater saw.
    pub requester: SocketAddr,
    pub bytes: Vec<u8>,
    /// The last block arrived and was acknowledged.
    pub complete: bool,
}

/// What a [`Script::Client`] command did.
#[derive(Debug)]
pub struct ClientRun {
    /// `None` if the command ran past its limit and was killed.
    pub status: Option<ExitStatus>,
    /// What it wrote to stdout and stderr.
    pub output: String,
    /// The file it wrote, if any.
    pub bytes: Option<Vec<u8>>,
}

/// What the peer saw.
#[derive(Debug, Default)]
pub struct Report {
    /// Where each Search came from.
    pub searches: Vec<SocketAddr>,
    /// Why each [`Script::Impaired`] session that did not complete ended.
    pub stops: Vec<Stop>,
    /// What crossed each proxy or relay, in session order.
    pub relayed: Vec<Observed>,
    /// The Upgrade request and its source.
    pub upgrade: Option<(Vec<u8>, SocketAddr)>,
    pub sessions: Vec<Session>,
    pub client: Option<ClientRun>,
    /// DATA packets for the stalled block, resends included.
    pub stalled_copies: usize,
    /// The ERROR the updater sent when it dropped a session.
    pub drop_error: Option<Vec<u8>>,
}

pub struct TestPeer {
    stop: Arc<AtomicBool>,
    search: Option<JoinHandle<io::Result<Vec<SocketAddr>>>>,
    upgrade: Option<JoinHandle<io::Result<Report>>>,
}

impl TestPeer {
    /// Answers Searches that reach `search_bind`:25122 for `modules`, and takes
    /// one Upgrade request on `address`:25124, from which it fetches the image
    /// from `host`:69 as `script` says.
    pub fn start(
        search_bind: Ipv4Addr,
        address: Ipv4Addr,
        host: Ipv4Addr,
        modules: Vec<Module>,
        script: Script,
    ) -> io::Result<Self> {
        Self::start_with_replies(
            search_bind,
            address,
            host,
            modules,
            script,
            SearchReplies::Unicast,
        )
    }

    /// [`TestPeer::start`], sending Search replies as `replies` says.
    pub fn start_with_replies(
        search_bind: Ipv4Addr,
        address: Ipv4Addr,
        host: Ipv4Addr,
        modules: Vec<Module>,
        script: Script,
        replies: SearchReplies,
    ) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let search_socket = bind(search_bind, SEARCH_PORT)?;
        let reply_socket = match replies {
            SearchReplies::Unicast => None,
            SearchReplies::LimitedBroadcast { address } => {
                let socket = bind(address, 0)?;
                socket.set_broadcast(true)?;
                Some(socket)
            }
        };
        let upgrade_socket = bind(address, UPGRADE_PORT)?;
        let search = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                answer_searches(&search_socket, reply_socket.as_ref(), &modules, &stop)
            })
        };
        let upgrade = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || take_upgrade(&upgrade_socket, address, host, script, &stop))
        };
        Ok(Self {
            stop,
            search: Some(search),
            upgrade: Some(upgrade),
        })
    }

    /// The peer has run its script, or stopped waiting for the Upgrade request.
    pub fn is_done(&self) -> bool {
        self.upgrade.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Stops the peer and returns what it saw. An error from the upgrade
    /// thread means the CLI did not do what the script expected.
    pub fn finish(mut self) -> io::Result<Report> {
        self.stop.store(true, Ordering::Relaxed);
        let searches = self
            .search
            .take()
            .expect("running")
            .join()
            .expect("search thread")?;
        let mut report = self
            .upgrade
            .take()
            .expect("running")
            .join()
            .expect("upgrade thread")?;
        report.searches = searches;
        Ok(report)
    }
}

impl Drop for TestPeer {
    /// Stops the threads and waits for them, so that the fixed ports are free
    /// for the next test.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(search) = self.search.take() {
            let _ = search.join();
        }
        if let Some(upgrade) = self.upgrade.take() {
            let _ = upgrade.join();
        }
    }
}

fn bind(address: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind((address, port))
        .map_err(|error| io::Error::new(error.kind(), format!("{address}:{port}: {error}")))?;
    socket.set_read_timeout(Some(POLL))?;
    Ok(socket)
}

/// The next datagram, or `None` once `stop` is set and nothing is left in the
/// socket. Stop is read before each wait, so a datagram that arrived before
/// it was set is still returned.
fn receive(socket: &UdpSocket, stop: &AtomicBool) -> io::Result<Option<(Vec<u8>, SocketAddr)>> {
    loop {
        let stopping = stop.load(Ordering::Relaxed);
        if let Some(datagram) = receive_once(socket)? {
            return Ok(Some(datagram));
        }
        if stopping {
            return Ok(None);
        }
    }
}

/// An error that ends a step because the test stopped the peer.
fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "the test stopped the peer")
}

fn answer_searches(
    socket: &UdpSocket,
    broadcast_from: Option<&UdpSocket>,
    modules: &[Module],
    stop: &AtomicBool,
) -> io::Result<Vec<SocketAddr>> {
    let mut searches = Vec::new();
    while let Some((request, from)) = receive(socket, stop)? {
        if request != SEARCH_REQUEST {
            continue;
        }
        searches.push(from);
        for module in modules {
            // A reply the CLI has stopped listening for is not an error here.
            let _ = match broadcast_from {
                None => socket.send_to(&module.search_reply(), from),
                Some(sender) => {
                    sender.send_to(&module.search_reply(), (Ipv4Addr::BROADCAST, from.port()))
                }
            };
        }
    }
    Ok(searches)
}

fn take_upgrade(
    socket: &UdpSocket,
    address: Ipv4Addr,
    host: Ipv4Addr,
    script: Script,
    stop: &AtomicBool,
) -> io::Result<Report> {
    let mut report = Report::default();
    let Some((request, from)) = receive(socket, stop)? else {
        return Ok(report);
    };
    report.upgrade = Some((request, from));
    if stop.load(Ordering::Relaxed) {
        // It arrived as the CLI exited: nobody is left to serve the image.
        return Ok(report);
    }
    let server = SocketAddr::from((host, TFTP_PORT));
    match script {
        Script::Fetch => fetch_once(address, server, None, None, stop, &mut report)?,
        Script::Abort {
            block,
            code,
            message,
        } => fetch_once(
            address,
            server,
            None,
            Some((block, code, message)),
            stop,
            &mut report,
        )?,
        Script::Stall { block } => {
            fetch_once(address, server, Some(block), None, stop, &mut report)?;
            fetch_once(address, server, None, None, stop, &mut report)?;
        }
        Script::Impaired {
            impairment,
            seed,
            timing,
            sessions,
        } => {
            for session in 0..sessions {
                if stop.load(Ordering::Relaxed) {
                    return Err(stopped());
                }
                let proxy = Proxy::start(address, server, impairment, seed + session as u64)?;
                let client = bind(address, 0)?;
                let fetched =
                    strict_client::fetch(&client, proxy.request, "peer-request.bin", timing)?;
                let complete = fetched.complete;
                let dropped = fetched.error.is_some();
                if dropped {
                    report.drop_error = fetched.error;
                }
                report.sessions.push(Session {
                    requester: proxy.upstream,
                    bytes: fetched.bytes,
                    complete,
                });
                report.relayed.push(proxy.finish()?);
                // A Drop session that came while the client dallied means
                // the updater never saw the last ACK: start again.
                if complete && !dropped {
                    break;
                }
                report
                    .stops
                    .push(if dropped { Stop::Dropped } else { Stop::GaveUp });
            }
        }
        Script::Client {
            command,
            directory,
            relay,
            limit,
        } => {
            let proxy = if relay {
                Some(Proxy::start(address, server, Impairment::NONE, 0)?)
            } else {
                None
            };
            let target = proxy.as_ref().map_or(server, |proxy| proxy.request);
            report.client = Some(run_client(&command, target, &directory, limit, stop)?);
            if let Some(proxy) = proxy {
                report.relayed.push(proxy.finish()?);
            }
        }
    }
    Ok(report)
}

fn fetch_once(
    address: Ipv4Addr,
    server: SocketAddr,
    stall: Option<u16>,
    abort: Option<(u16, u16, &str)>,
    stop: &AtomicBool,
    report: &mut Report,
) -> io::Result<()> {
    let client = bind(address, 0)?;
    let (bytes, complete) = fetch(&client, server, stall, abort, stop, report)?;
    report.sessions.push(Session {
        requester: client.local_addr()?,
        bytes,
        complete,
    });
    Ok(())
}

/// The file a [`Script::Client`] command writes, in its directory.
pub const CLIENT_OUTPUT: &str = "fetched.bin";
/// Where a [`Script::Client`] command's stdout and stderr go.
const CLIENT_LOG: &str = "client.log";

fn run_client(
    command: &str,
    server: SocketAddr,
    directory: &Path,
    limit: Duration,
    stop: &AtomicBool,
) -> io::Result<ClientRun> {
    let output = directory.join(CLIENT_OUTPUT);
    match fs::remove_file(&output) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let log = File::create(directory.join(CLIENT_LOG))?;
    let mut child = Command::new("sh")
        .args(["-c", command, "sh"])
        .arg(server.ip().to_string())
        .arg(server.port().to_string())
        .arg(CLIENT_OUTPUT)
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Its own process group, so that a timeout stops every process it
        // started, such as QEMU under a driver script.
        .process_group(0)
        .spawn()?;
    let deadline = Instant::now() + limit;
    let mut status = None;
    while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
        status = child.try_wait()?;
        if status.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if status.is_none() {
        // The child is not reaped yet, so its group ID is still its own:
        // stop the shell and everything it started.
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stderr(Stdio::null())
            .status();
    }
    child.wait()?;
    Ok(ClientRun {
        status,
        output: fs::read_to_string(directory.join(CLIENT_LOG)).unwrap_or_default(),
        bytes: fs::read(&output).ok(),
    })
}

/// Runs one read session from `client`, returning the bytes it delivered and
/// whether the last block arrived.
fn fetch(
    client: &UdpSocket,
    server: SocketAddr,
    stall: Option<u16>,
    abort: Option<(u16, u16, &str)>,
    stop: &AtomicBool,
    report: &mut Report,
) -> io::Result<(Vec<u8>, bool)> {
    client.send_to(b"\0\x01peer-request.bin\0octet\0", server)?;
    let mut received = Vec::new();
    let mut next = 1_u16;
    let deadline = Instant::now() + STEP_LIMIT;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(stopped());
        }
        if Instant::now() > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the session stopped",
            ));
        }
        let Some((packet, from)) = receive_once(client)? else {
            continue;
        };
        match packet.get(..2) {
            Some([0, 3]) if packet.len() >= 4 => {}
            Some([0, 5]) => {
                report.drop_error = Some(packet);
                return Ok((received, false));
            }
            _ => return Err(io::Error::other(format!("not DATA: {packet:02x?}"))),
        }
        let block = u16::from_be_bytes([packet[2], packet[3]]);
        if stall == Some(block) {
            report.stalled_copies += 1;
            continue;
        }
        if let Some((at, code, message)) = abort
            && at == block
        {
            let mut error = vec![0, 5];
            error.extend_from_slice(&code.to_be_bytes());
            error.extend_from_slice(message.as_bytes());
            error.push(0);
            client.send_to(&error, from)?;
            return Ok((received, false));
        }
        if block == next {
            received.extend_from_slice(&packet[4..]);
            next = next.wrapping_add(1);
        }
        client.send_to(&[0, 4, packet[2], packet[3]], from)?;
        if block == next.wrapping_sub(1) && packet.len() < 4 + BLOCK_SIZE {
            return Ok((received, true));
        }
    }
}

/// One datagram, or `None` if none arrives within [`POLL`].
fn receive_once(socket: &UdpSocket) -> io::Result<Option<(Vec<u8>, SocketAddr)>> {
    let mut buffer = [0; 1500];
    match socket.recv_from(&mut buffer) {
        Ok((len, from)) => Ok(Some((buffer[..len].to_vec(), from))),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

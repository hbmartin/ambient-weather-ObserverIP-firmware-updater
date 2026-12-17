//! A **Loopback test peer** that the real `observerip` binary talks to over UDP:
//! it answers Searches for scripted modules, takes the Upgrade request, then
//! fetches the image over TFTP the way the script says.

use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::impairment::{Impairment, Proxy};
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
    /// Run a TFTP client with `sh -c`, after replacing `{server}` with the
    /// updater's address and `{output}` with `output`.
    Client {
        command: String,
        output: PathBuf,
        limit: Duration,
    },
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
    pub output: String,
    /// The file it wrote, if any.
    pub bytes: Option<Vec<u8>>,
}

/// What the peer saw.
#[derive(Debug, Default)]
pub struct Report {
    pub searches: usize,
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
    search: Option<JoinHandle<usize>>,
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
        let stop = Arc::new(AtomicBool::new(false));
        let search_socket = bind(search_bind, SEARCH_PORT)?;
        let upgrade_socket = bind(address, UPGRADE_PORT)?;
        let search = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || answer_searches(&search_socket, &modules, &stop))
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
            .expect("search thread");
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
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn bind(address: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind((address, port))
        .map_err(|error| io::Error::new(error.kind(), format!("{address}:{port}: {error}")))?;
    socket.set_read_timeout(Some(POLL))?;
    Ok(socket)
}

/// The next datagram, or `None` once `stop` is set.
fn receive(socket: &UdpSocket, stop: &AtomicBool) -> io::Result<Option<(Vec<u8>, SocketAddr)>> {
    while !stop.load(Ordering::Relaxed) {
        if let Some(datagram) = receive_once(socket)? {
            return Ok(Some(datagram));
        }
    }
    Ok(None)
}

fn answer_searches(socket: &UdpSocket, modules: &[Module], stop: &AtomicBool) -> usize {
    let mut searches = 0;
    while let Ok(Some((request, from))) = receive(socket, stop) {
        if request != SEARCH_REQUEST {
            continue;
        }
        searches += 1;
        for module in modules {
            // A reply the CLI has stopped listening for is not an error here.
            let _ = socket.send_to(&module.search_reply(), from);
        }
    }
    searches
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
    let server = SocketAddr::from((host, TFTP_PORT));
    match script {
        Script::Fetch => fetch_once(address, server, None, None, &mut report)?,
        Script::Abort {
            block,
            code,
            message,
        } => fetch_once(
            address,
            server,
            None,
            Some((block, code, message)),
            &mut report,
        )?,
        Script::Stall { block } => {
            fetch_once(address, server, Some(block), None, &mut report)?;
            fetch_once(address, server, None, None, &mut report)?;
        }
        Script::Impaired {
            impairment,
            seed,
            timing,
            sessions,
        } => {
            for session in 0..sessions {
                let proxy = Proxy::start(address, server, impairment, seed + session as u64)?;
                let client = bind(address, 0)?;
                let fetched =
                    strict_client::fetch(&client, proxy.request, "peer-request.bin", timing)?;
                let complete = fetched.complete;
                if fetched.error.is_some() {
                    report.drop_error = fetched.error;
                }
                report.sessions.push(Session {
                    requester: proxy.upstream,
                    bytes: fetched.bytes,
                    complete,
                });
                proxy.finish()?;
                if complete {
                    break;
                }
            }
        }
        Script::Client {
            command,
            output,
            limit,
        } => report.client = Some(run_client(&command, server, &output, limit)?),
    }
    Ok(report)
}

fn fetch_once(
    address: Ipv4Addr,
    server: SocketAddr,
    stall: Option<u16>,
    abort: Option<(u16, u16, &str)>,
    report: &mut Report,
) -> io::Result<()> {
    let client = bind(address, 0)?;
    let (bytes, complete) = fetch(&client, server, stall, abort, report)?;
    report.sessions.push(Session {
        requester: client.local_addr()?,
        bytes,
        complete,
    });
    Ok(())
}

fn run_client(
    command: &str,
    server: SocketAddr,
    output: &PathBuf,
    limit: Duration,
) -> io::Result<ClientRun> {
    match fs::remove_file(output) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let command = command
        .replace("{server}", &server.ip().to_string())
        .replace("{output}", &output.display().to_string());
    let mut child = Command::new("sh")
        .args(["-c", &command])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + limit;
    let mut status = None;
    while Instant::now() < deadline {
        status = child.try_wait()?;
        if status.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if status.is_none() {
        child.kill()?;
    }
    let finished = child.wait_with_output()?;
    let output_text = format!(
        "{}{}",
        String::from_utf8_lossy(&finished.stdout),
        String::from_utf8_lossy(&finished.stderr)
    );
    Ok(ClientRun {
        status,
        output: output_text,
        bytes: fs::read(output).ok(),
    })
}

/// Runs one read session from `client`, returning the bytes it delivered and
/// whether the last block arrived.
fn fetch(
    client: &UdpSocket,
    server: SocketAddr,
    stall: Option<u16>,
    abort: Option<(u16, u16, &str)>,
    report: &mut Report,
) -> io::Result<(Vec<u8>, bool)> {
    client.send_to(b"\0\x01peer-request.bin\0octet\0", server)?;
    let mut received = Vec::new();
    let mut next = 1_u16;
    let deadline = Instant::now() + STEP_LIMIT;
    loop {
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

//! A **Loopback test peer** that the real `observerip` binary talks to over UDP:
//! it answers Searches for scripted modules, checks the Upgrade request, then
//! fetches the image over TFTP the way the script says.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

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
#[derive(Clone, Copy, Debug)]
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
}

/// What the peer saw.
#[derive(Debug, Default)]
pub struct Report {
    pub searches: usize,
    /// The Upgrade request and its source.
    pub upgrade: Option<(Vec<u8>, SocketAddr)>,
    /// Each read request's source, and the image bytes that session delivered.
    pub sessions: Vec<(SocketAddr, Vec<u8>)>,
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
    let client = bind(address, 0)?;
    let stall = match script {
        Script::Stall { block } => Some(block),
        _ => None,
    };
    let abort = match script {
        Script::Abort {
            block,
            code,
            message,
        } => Some((block, code, message)),
        _ => None,
    };
    let session = fetch(&client, server, stall, abort, &mut report)?;
    report.sessions.push((client.local_addr()?, session));
    if stall.is_some() {
        let client = bind(address, 0)?;
        let session = fetch(&client, server, None, None, &mut report)?;
        report.sessions.push((client.local_addr()?, session));
    }
    Ok(report)
}

/// Runs one read session from `client`, returning the bytes it delivered.
fn fetch(
    client: &UdpSocket,
    server: SocketAddr,
    stall: Option<u16>,
    abort: Option<(u16, u16, &str)>,
    report: &mut Report,
) -> io::Result<Vec<u8>> {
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
                return Ok(received);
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
            return Ok(received);
        }
        if block == next {
            received.extend_from_slice(&packet[4..]);
            next = next.wrapping_add(1);
        }
        client.send_to(&[0, 4, packet[2], packet[3]], from)?;
        if block == next.wrapping_sub(1) && packet.len() < 4 + BLOCK_SIZE {
            return Ok(received);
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

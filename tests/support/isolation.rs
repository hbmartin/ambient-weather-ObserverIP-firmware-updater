//! Keeps the real `observerip` binary off every real network in tests that
//! run it, so that a test that loses its `--broadcast`, or a parser that
//! mistakes an option for a command, cannot reach a module on the LAN.
//!
//! - On Linux the tests run under `scripts/netns-run.sh`, which makes two
//!   network namespaces joined by one veth link. [`require_isolated_pair`]
//!   checks that link and the namespaces before a test opens a socket. It
//!   trusts no command from the environment: it opens the CLI's namespace by
//!   the PID that holds it, checks that namespace, and enters it afterwards
//!   only through the handle it checked.
//! - On macOS the CLI runs under `sandbox-exec` with
//!   `scripts/localhost-only.sb`, which lets it send only to 127.0.0.1.
//!   [`sandbox`] checks once, with this test binary as a one-shot sender, that
//!   the sandbox refuses a send to 127.0.0.2, which the kernel keeps on this
//!   host anyway, while it allows the same send to 127.0.0.1.
//!
//! Other systems have neither, so the tests that need them fail there.

#![allow(dead_code)]

use std::collections::BTreeSet;
use std::env;
use std::fs::{self, File};
use std::io::Read as _;
use std::net::{Ipv4Addr, UdpSocket};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::process::{self, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

/// The variable in which `scripts/netns-run.sh` names the process that holds
/// the CLI's network namespace.
const CLI_PID: &str = "OBSERVERIP_NETNS_CLI_PID";
/// The test peer's end of the veth link, in the namespace where
/// `scripts/netns-run.sh` runs its command.
const COMMAND_LINK: &str = "peer0";
/// The CLI's end of the veth link, in the CLI's namespace.
const CLI_LINK: &str = "cli0";

/// The CLI's network namespace from `scripts/netns-run.sh`, held open after
/// [`require_isolated_pair`] checked it and this test's own. Keep it while the
/// CLI runs: [`IsolatedPair::cli_prefix`] enters the namespace through it.
#[derive(Debug)]
pub struct IsolatedPair {
    namespace: File,
}

impl IsolatedPair {
    /// The command prefix that runs a program in the CLI's namespace: the one
    /// that was checked, even if the process that held it has gone since.
    pub fn cli_prefix(&self) -> Vec<String> {
        enter(&self.namespace)
    }
}

/// `nsenter` into the network namespace `namespace` holds, by this process's
/// handle to it.
fn enter(namespace: &File) -> Vec<String> {
    vec![
        "nsenter".to_owned(),
        format!("--net=/proc/{}/fd/{}", process::id(), namespace.as_raw_fd()),
        "--".to_owned(),
    ]
}

/// Fails unless this test runs in the namespace pair of `scripts/netns-run.sh`:
/// this namespace has only loopback and `peer0`, the CLI's has only loopback
/// and `cli0`, the two are the ends of one veth link whose namespace IDs name
/// each other's namespace, the namespaces differ but share this user
/// namespace, and neither has a default route in any routing table.
///
/// # Panics
///
/// When any of that does not hold, or the checks cannot run.
pub fn require_isolated_pair() -> IsolatedPair {
    let pid: u32 = env::var(CLI_PID)
        .ok()
        .and_then(|pid| pid.parse().ok())
        .unwrap_or_else(|| panic!("{}: {CLI_PID} names no process", guidance()));
    let namespace = File::open(format!("/proc/{pid}/ns/net"))
        .unwrap_or_else(|error| panic!("{}: process {pid}'s namespace ({error})", guidance()));
    let inode = |path: &str| {
        fs::metadata(path)
            .unwrap_or_else(|error| panic!("{}: {path} ({error})", guidance()))
            .ino()
    };
    let user = |path: &str| {
        fs::read_link(path)
            .unwrap_or_else(|error| panic!("{}: {path} ({error})", guidance()))
            .to_string_lossy()
            .into_owned()
    };
    let cli_inode = namespace
        .metadata()
        .unwrap_or_else(|error| panic!("{}: the CLI's namespace ({error})", guidance()))
        .ino();
    let cli_user = user(&format!("/proc/{pid}/ns/user"));
    // The user namespace was read by PID, so the PID must still hold the
    // namespace that was opened.
    assert_eq!(
        inode(&format!("/proc/{pid}/ns/net")),
        cli_inode,
        "{}: process {pid} left the namespace that was opened",
        guidance()
    );
    let prefix = enter(&namespace);
    let links = |prefix: &[String], name: &str| {
        parse_links(&run(prefix, &["ip", "-o", "-d", "link", "show"]))
            .unwrap_or_else(|error| panic!("{}: {name}: {error}", guidance()))
    };
    let (peer, client) = check_pair(
        &links(&[], "this namespace"),
        &links(&prefix, "the CLI's namespace"),
    )
    .unwrap_or_else(|error| panic!("{}: {error}", guidance()));
    let listed = |prefix: &[String], pid: u32| {
        let task = pid.to_string();
        let listing = run(
            prefix,
            &[
                "lsns",
                "--noheadings",
                "--raw",
                "--type",
                "net",
                "--task",
                &task,
                "--output",
                "NS,NETNSID",
            ],
        );
        parse_listed(&listing).unwrap_or_else(|error| panic!("{}: {error}", guidance()))
    };
    let identities = Identities {
        own_inode: inode("/proc/self/ns/net"),
        cli_inode,
        own_user: user("/proc/self/ns/user"),
        cli_user,
        cli_here: listed(&[], pid),
        own_there: listed(&prefix, process::id()),
    };
    if let Err(error) = check_identities(&peer, &client, &identities) {
        panic!("{}: {error}", guidance());
    }
    for (name, prefix) in [("this namespace", &[][..]), ("the CLI's", &prefix[..])] {
        for family in ["-4", "-6"] {
            let routes = run(
                prefix,
                &[
                    "ip", family, "route", "show", "table", "all", "exact", "default",
                ],
            );
            assert!(
                routes.trim().is_empty(),
                "{}: {name} has a default route: {routes}",
                guidance()
            );
        }
    }
    IsolatedPair { namespace }
}

/// Runs `args` under `prefix` and returns its stdout, failing unless it
/// succeeds.
fn run(prefix: &[String], args: &[&str]) -> String {
    let mut words = prefix
        .iter()
        .map(String::as_str)
        .chain(args.iter().copied());
    let program = words.next().expect("a program");
    let output = Command::new(program)
        .args(words)
        .output()
        .unwrap_or_else(|error| panic!("{}: running {program}: {error}", guidance()));
    assert!(
        output.status.success(),
        "{}: {prefix:?} {args:?}: {output:?}",
        guidance()
    );
    String::from_utf8(output.stdout).expect("UTF-8 output")
}

/// One link from `ip -o -d link show`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Link {
    index: u32,
    name: String,
    /// The index after `@if`: a veth link's peer, in the peer's namespace.
    peer: Option<u32>,
    /// `link-netnsid`: the ID this namespace gave the peer's namespace.
    peer_namespace: Option<u32>,
    loopback: bool,
    veth: bool,
}

/// Every link in `ip -o -d link show` output, such as
/// `3: peer0@if2: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 ... link-netnsid 0 ... \    veth ...`.
/// It lists links that are down too.
fn parse_links(listing: &str) -> Result<Vec<Link>, String> {
    let links = listing
        .lines()
        .map(|line| parse_link(line).ok_or_else(|| format!("cannot read {line:?}")))
        .collect::<Result<Vec<_>, _>>()?;
    if links.is_empty() {
        return Err("ip listed no links".into());
    }
    Ok(links)
}

fn parse_link(line: &str) -> Option<Link> {
    let (index, rest) = line.split_once(": ")?;
    let (name, rest) = rest.split_once(": ")?;
    let (name, peer) = match name.split_once('@') {
        Some((name, peer)) => (name, Some(peer.strip_prefix("if")?.parse().ok()?)),
        None => (name, None),
    };
    if name.is_empty() || !rest.starts_with('<') {
        return None;
    }
    let words: Vec<&str> = rest
        .split(|c: char| c.is_whitespace() || c == '\\')
        .filter(|word| !word.is_empty())
        .collect();
    let peer_namespace = match words.iter().position(|word| *word == "link-netnsid") {
        Some(at) => Some(words.get(at + 1)?.parse().ok()?),
        None => None,
    };
    Some(Link {
        index: index.parse().ok()?,
        name: name.to_owned(),
        peer,
        peer_namespace,
        loopback: words.contains(&"link/loopback"),
        veth: words.contains(&"veth"),
    })
}

/// Checks that `own` holds only loopback and `peer0`, `cli` only loopback and
/// `cli0`, and that `peer0` and `cli0` are veth links whose indices name each
/// other. Returns the two ends.
fn check_pair(own: &[Link], cli: &[Link]) -> Result<(Link, Link), String> {
    let only = |links: &[Link], end: &str| -> Result<Link, String> {
        let names: BTreeSet<&str> = links.iter().map(|link| link.name.as_str()).collect();
        let expected = BTreeSet::from(["lo", end]);
        if names != expected || links.len() != expected.len() {
            return Err(format!("links {names:?}, expected only {expected:?}"));
        }
        let lo = links.iter().find(|link| link.name == "lo").expect("listed");
        if !lo.loopback {
            return Err(format!("lo is not a loopback link: {lo:?}"));
        }
        let end = links.iter().find(|link| link.name == end).expect("listed");
        if !end.veth {
            return Err(format!("{} is not a veth link: {end:?}", end.name));
        }
        Ok(end.clone())
    };
    let peer = only(own, COMMAND_LINK)?;
    let client = only(cli, CLI_LINK)?;
    if peer.peer != Some(client.index) || client.peer != Some(peer.index) {
        return Err(format!(
            "{} and {} are not the two ends of one veth link: {peer:?}, {client:?}",
            peer.name, client.name
        ));
    }
    Ok((peer, client))
}

/// A network namespace as `lsns --output NS,NETNSID` lists it: its inode, and
/// the ID that the namespace `lsns` ran in gave it, if any (`lsns` prints
/// `unassigned` or nothing when there is none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Listed {
    inode: u64,
    id: Option<u32>,
}

/// The one namespace in `lsns --noheadings --raw --output NS,NETNSID` output.
fn parse_listed(listing: &str) -> Result<Listed, String> {
    let mut lines = listing.lines().filter(|line| !line.trim().is_empty());
    let (Some(line), None) = (lines.next(), lines.next()) else {
        return Err(format!("lsns listed {listing:?}, not one namespace"));
    };
    let mut words = line.split_whitespace();
    let inode = words
        .next()
        .and_then(|inode| inode.parse().ok())
        .ok_or_else(|| format!("cannot read {line:?}"))?;
    let id = match words.next() {
        None | Some("unassigned") => None,
        Some(id) => Some(id.parse().map_err(|_| format!("cannot read {line:?}"))?),
    };
    if words.next().is_some() {
        return Err(format!("cannot read {line:?}"));
    }
    Ok(Listed { inode, id })
}

/// What the pair check learns about the two namespaces, besides their links.
#[derive(Debug, Clone)]
struct Identities {
    /// This namespace's inode.
    own_inode: u64,
    /// The inode of the CLI's namespace, from the handle that was opened.
    cli_inode: u64,
    /// The user namespaces of this process and of the CLI's, as `/proc` names
    /// them.
    own_user: String,
    cli_user: String,
    /// The CLI's namespace as `lsns` lists it here.
    cli_here: Listed,
    /// This namespace as `lsns` lists it in the CLI's namespace.
    own_there: Listed,
}

/// Checks that the namespaces differ, belong to one user namespace, and are
/// the ones whose IDs `peer` and `client` name for their other ends: the veth
/// indices alone could match by chance in an unrelated namespace.
fn check_identities(peer: &Link, client: &Link, ids: &Identities) -> Result<(), String> {
    if ids.own_inode == ids.cli_inode {
        return Err("the CLI's namespace is this one".into());
    }
    if ids.own_user != ids.cli_user {
        return Err(format!(
            "the CLI's namespace belongs to user namespace {}, not this one's {}",
            ids.cli_user, ids.own_user
        ));
    }
    if ids.cli_here.inode != ids.cli_inode || ids.own_there.inode != ids.own_inode {
        return Err(format!(
            "lsns listed other namespaces than the two checked: {ids:?}"
        ));
    }
    for (end, namespace, other) in [
        (peer, ids.cli_here, "the CLI's namespace"),
        (client, ids.own_there, "this namespace"),
    ] {
        match (end.peer_namespace, namespace.id) {
            (Some(link), Some(id)) if link == id => {}
            (link, id) => {
                return Err(format!(
                    "{}'s other end is in the namespace with ID {link:?}, but {other} has ID {id:?}",
                    end.name
                ));
            }
        }
    }
    Ok(())
}

/// A destination that the kernel keeps on loopback (127.0.0.0/8, RFC 1122
/// §3.2.1.3) and that the sandbox profile does not count as `localhost`.
const CONTAINED_PROBE: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
/// The variables that make [`sandbox_probe`] send: which destination, and to
/// which port.
const PROBE: &str = "OBSERVERIP_SANDBOX_PROBE";
const PROBE_PORT: &str = "OBSERVERIP_SANDBOX_PROBE_PORT";
/// The probe's exit codes: it sent, the system refused the send with EPERM,
/// or anything else went wrong.
const SENT: i32 = 0;
const REFUSED: i32 = 3;
const FAILED: i32 = 4;
const EPERM: i32 = 1;
const PROBE_PAYLOAD: &[u8] = b"observerip sandbox probe";
/// How long one sandboxed probe may take.
const PROBE_LIMIT: Duration = Duration::from_secs(10);

/// Where [`sandbox_probe`] sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probe {
    /// 127.0.0.1, which the sandbox allows.
    Allowed,
    /// [`CONTAINED_PROBE`], which it must refuse.
    Contained,
}

impl Probe {
    fn name(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Contained => "contained",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [Self::Allowed, Self::Contained]
            .into_iter()
            .find(|probe| probe.name() == name)
    }

    fn destination(self) -> Ipv4Addr {
        match self {
            Self::Allowed => Ipv4Addr::LOCALHOST,
            Self::Contained => CONTAINED_PROBE,
        }
    }
}

/// The one-shot sender that [`sandbox`] runs this test binary as, inside the
/// sandbox. Without [`PROBE`] set it does nothing. With it, it sends one
/// datagram from an ephemeral port on 127.0.0.1 to the probe's destination and
/// exits with [`SENT`], [`REFUSED`] or [`FAILED`].
#[test]
fn sandbox_probe() {
    let Ok(name) = env::var(PROBE) else {
        return;
    };
    let port = env::var(PROBE_PORT)
        .ok()
        .and_then(|port| port.parse::<u16>().ok());
    let code = match (Probe::parse(&name), port) {
        (Some(probe), Some(port)) => match UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .and_then(|socket| socket.send_to(PROBE_PAYLOAD, (probe.destination(), port)))
        {
            Ok(_) => SENT,
            Err(error) if error.raw_os_error() == Some(EPERM) => REFUSED,
            Err(_) => FAILED,
        },
        _ => FAILED,
    };
    process::exit(code);
}

/// The command prefix that runs the CLI sandboxed to loopback with the profile
/// in `repository`, after checking once that the sandbox refuses a send that
/// the kernel would keep on this host anyway:
///
/// 1. `route` must send 127.0.0.2 to `lo0`, so even a send that the sandbox
///    let through stays on this host.
/// 2. In the sandbox, this test binary sends one datagram to 127.0.0.1, which
///    must arrive: binding and sending work there.
/// 3. In the sandbox, the same sender's send to 127.0.0.2 must fail with
///    EPERM. It differs from step 2 only in its destination, so the refusal
///    came from the send.
///
/// The probes use ephemeral ports, not the CLI's, so this needs no port lock.
///
/// # Panics
///
/// When any step fails, or the sandbox cannot start.
pub fn sandbox(repository: &Path) -> Vec<String> {
    static CHECKED: OnceLock<Result<(), String>> = OnceLock::new();
    let profile = repository.join("scripts/localhost-only.sb");
    let prefix = vec![
        "sandbox-exec".to_owned(),
        "-f".to_owned(),
        profile.to_str().expect("UTF-8 path").to_owned(),
    ];
    let checked = CHECKED.get_or_init(|| check_sandbox(&prefix));
    if let Err(error) = checked {
        panic!("{error}");
    }
    prefix
}

fn check_sandbox(prefix: &[String]) -> Result<(), String> {
    let route = Command::new("route")
        .args(["-n", "get", &CONTAINED_PROBE.to_string()])
        .output()
        .map_err(|error| format!("running route: {error}"))?;
    let interface = String::from_utf8_lossy(&route.stdout)
        .lines()
        .find_map(|line| line.trim().strip_prefix("interface: ").map(str::to_owned));
    if !route.status.success() || interface.as_deref() != Some("lo0") {
        return Err(format!(
            "{CONTAINED_PROBE} does not route to lo0, so the sandbox check could reach a network: {route:?}"
        ));
    }
    let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|socket| {
            socket.set_read_timeout(Some(PROBE_LIMIT))?;
            Ok(socket)
        })
        .map_err(|error| format!("binding the probe's receiver: {error}"))?;
    let port = receiver
        .local_addr()
        .map_err(|error| format!("the probe's receiver: {error}"))?
        .port();

    let (status, output) = probe(prefix, Probe::Allowed, port)?;
    if status.code() != Some(SENT) {
        return Err(format!(
            "the sandboxed probe could not send to 127.0.0.1, so a refusal would prove nothing: {status}: {output}"
        ));
    }
    let mut buffer = [0; 64];
    match receiver.recv_from(&mut buffer) {
        Ok((len, from)) if &buffer[..len] == PROBE_PAYLOAD && from.ip() == Ipv4Addr::LOCALHOST => {}
        other => {
            return Err(format!(
                "the sandboxed probe's datagram to 127.0.0.1 did not arrive: {other:?}"
            ));
        }
    }

    let (status, output) = probe(prefix, Probe::Contained, port)?;
    if status.code() != Some(REFUSED) {
        return Err(format!(
            "the sandbox did not refuse a send to {CONTAINED_PROBE} with EPERM: {status}: {output}"
        ));
    }
    Ok(())
}

/// Runs [`sandbox_probe`] in this test binary under `prefix`, killing it past
/// [`PROBE_LIMIT`]. Returns its status and what it printed.
fn probe(prefix: &[String], probe: Probe, port: u16) -> Result<(ExitStatus, String), String> {
    let binary = env::current_exe().map_err(|error| format!("this test binary: {error}"))?;
    let mut child = Command::new(&prefix[0])
        .args(&prefix[1..])
        .arg(binary)
        .args([
            "--exact",
            "isolation::sandbox_probe",
            "--test-threads=1",
            "--quiet",
        ])
        .env(PROBE, probe.name())
        .env(PROBE_PORT, port.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("running sandbox-exec: {error}"))?;
    let deadline = Instant::now() + PROBE_LIMIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "the sandboxed {} probe ran past {PROBE_LIMIT:?}",
                    probe.name()
                ));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("waiting for the sandboxed probe: {error}"));
            }
        }
    };
    // It has exited, so what it printed is all in the pipes.
    let mut output = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut output);
    }
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut output);
    }
    Ok((status, output))
}

fn guidance() -> &'static str {
    "tests that run the CLI run only in the network namespaces of scripts/netns-run.sh on Linux"
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: &str = "1: lo: <LOOPBACK,UP,LOWER_UP> mtu 65536 qdisc noqueue state UNKNOWN mode DEFAULT group default qlen 1000\\    link/loopback 00:00:00:00:00:00 brd 00:00:00:00:00:00 promiscuity 0 allmulti 0 minmtu 0 maxmtu 0 addrgenmode eui64 numtxqueues 1 numrxqueues 1\n\
                       3: peer0@if2: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc noqueue state UP mode DEFAULT group default qlen 1000\\    link/ether 6a:3b:0c:11:22:33 brd ff:ff:ff:ff:ff:ff link-netnsid 0 promiscuity 0 allmulti 0 minmtu 68 maxmtu 65535 \\    veth addrgenmode eui64 numtxqueues 1 numrxqueues 1\n";
    const CLI: &str = "1: lo: <LOOPBACK,UP,LOWER_UP> mtu 65536 qdisc noqueue state UNKNOWN mode DEFAULT group default qlen 1000\\    link/loopback 00:00:00:00:00:00 brd 00:00:00:00:00:00 promiscuity 0\n\
                       2: cli0@if3: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc noqueue state UP mode DEFAULT group default qlen 1000\\    link/ether 6a:3b:0c:44:55:66 brd ff:ff:ff:ff:ff:ff link-netnsid 0 promiscuity 0 \\    veth addrgenmode eui64\n";
    const UPLINK: &str = "4: eth0: <BROADCAST,MULTICAST> mtu 1500 qdisc noop state DOWN mode DEFAULT group default qlen 1000\\    link/ether 00:11:22:33:44:55 brd ff:ff:ff:ff:ff:ff promiscuity 0\n";

    fn pair(own: &str, cli: &str) -> Result<(Link, Link), String> {
        check_pair(&parse_links(own)?, &parse_links(cli)?)
    }

    /// The namespaces netns-run.sh makes, as the checks see them.
    fn identities() -> Identities {
        Identities {
            own_inode: 4_026_532_281,
            cli_inode: 4_026_532_345,
            own_user: "user:[4026532280]".into(),
            cli_user: "user:[4026532280]".into(),
            cli_here: Listed {
                inode: 4_026_532_345,
                id: Some(0),
            },
            own_there: Listed {
                inode: 4_026_532_281,
                id: Some(0),
            },
        }
    }

    fn identified(own: &str, cli: &str, ids: &Identities) -> Result<(), String> {
        let (peer, client) = pair(own, cli)?;
        check_identities(&peer, &client, ids)
    }

    #[test]
    fn accepts_the_pair_netns_run_makes() {
        let links = parse_links(OWN).expect("links");
        assert_eq!(links[1].name, "peer0");
        assert_eq!((links[1].index, links[1].peer), (3, Some(2)));
        assert_eq!(links[1].peer_namespace, Some(0));
        assert!(links[0].loopback && links[1].veth);
        identified(OWN, CLI, &identities()).expect("the netns-run.sh pair");
    }

    #[test]
    fn refuses_an_empty_or_unreadable_listing() {
        assert!(parse_links("").is_err());
        assert!(parse_links("garbage\n").is_err());
        assert!(parse_links("2: peer0@NONE: <BROADCAST> mtu 1500\n").is_err());
        assert!(parse_links("2: peer0@if3: <BROADCAST> link-netnsid x veth\n").is_err());
        assert!(parse_links(&format!("{OWN}something else\n")).is_err());
    }

    #[test]
    fn refuses_another_link_even_one_that_is_down() {
        assert!(
            pair(&format!("{OWN}{UPLINK}"), CLI).is_err(),
            "this namespace"
        );
        assert!(pair(OWN, &format!("{CLI}{UPLINK}")).is_err(), "the CLI's");
        let lo_only = OWN.lines().next().expect("lo");
        assert!(pair(lo_only, CLI).is_err(), "no peer0");
        assert!(pair(OWN, OWN).is_err(), "the CLI in this namespace");
    }

    #[test]
    fn refuses_links_that_are_not_one_veth_pair() {
        assert!(pair(OWN, &CLI.replace("cli0@if3", "cli0@if7")).is_err());
        assert!(pair(&OWN.replace("peer0@if2", "peer0@if9"), CLI).is_err());
        assert!(pair(&OWN.replace(" veth ", " dummy "), CLI).is_err());
        assert!(pair(OWN, &CLI.replace("link/loopback", "link/ether")).is_err());
    }

    /// Matching indices prove nothing on their own: they are local to each
    /// namespace, so an unrelated namespace can have them too.
    #[test]
    fn refuses_matching_indices_whose_peer_is_another_namespace() {
        let elsewhere = OWN.replace("link-netnsid 0", "link-netnsid 1");
        assert!(pair(&elsewhere, CLI).is_ok(), "the indices still match");
        assert!(identified(&elsewhere, CLI, &identities()).is_err());
        let mut ids = identities();
        ids.own_there.id = Some(5);
        assert!(identified(OWN, CLI, &ids).is_err(), "cli0's other end");
        let mut ids = identities();
        ids.cli_here.id = None;
        assert!(identified(OWN, CLI, &ids).is_err(), "no ID assigned");
    }

    #[test]
    fn refuses_a_veth_end_without_a_namespace_id() {
        let unlinked = CLI.replace("link-netnsid 0 ", "");
        assert_eq!(
            parse_links(&unlinked).expect("links")[1].peer_namespace,
            None
        );
        assert!(identified(OWN, &unlinked, &identities()).is_err());
    }

    #[test]
    fn refuses_namespaces_that_are_not_the_two_checked() {
        let mut ids = identities();
        ids.cli_user = "user:[4026531837]".into();
        assert!(
            identified(OWN, CLI, &ids).is_err(),
            "another user namespace"
        );
        let mut ids = identities();
        ids.cli_inode = ids.own_inode;
        ids.cli_here.inode = ids.own_inode;
        assert!(identified(OWN, CLI, &ids).is_err(), "the same namespace");
        let mut ids = identities();
        ids.cli_here.inode += 1;
        assert!(identified(OWN, CLI, &ids).is_err(), "lsns saw another one");
    }

    #[test]
    fn reads_what_lsns_lists() {
        assert_eq!(
            parse_listed("4026532345 0\n"),
            Ok(Listed {
                inode: 4_026_532_345,
                id: Some(0)
            })
        );
        for unassigned in ["4026532345\n", "4026532345 unassigned\n"] {
            assert_eq!(
                parse_listed(unassigned),
                Ok(Listed {
                    inode: 4_026_532_345,
                    id: None
                }),
                "{unassigned:?}"
            );
        }
        assert!(parse_listed("").is_err());
        assert!(parse_listed("4026532345 0\n4026532346 1\n").is_err());
        assert!(parse_listed("net 0\n").is_err());
        assert!(parse_listed("4026532345 0 extra\n").is_err());
    }

    #[test]
    fn a_probe_has_only_the_two_typed_destinations() {
        assert_eq!(Probe::parse("allowed"), Some(Probe::Allowed));
        assert_eq!(Probe::parse("contained"), Some(Probe::Contained));
        assert_eq!(Probe::parse("127.0.0.1"), None);
        assert_eq!(Probe::Allowed.destination(), Ipv4Addr::LOCALHOST);
        assert_eq!(Probe::Contained.destination(), Ipv4Addr::new(127, 0, 0, 2));
    }
}

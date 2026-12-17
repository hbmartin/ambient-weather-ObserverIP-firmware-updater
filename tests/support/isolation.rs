//! Keeps the real `observerip` binary off every real network in tests that
//! run it, so that a test that loses its `--broadcast`, or a parser that
//! mistakes an option for a command, cannot reach a module on the LAN.
//!
//! - On Linux the tests run under `scripts/netns-run.sh`, which makes two
//!   network namespaces joined by one veth link. [`require_isolated_pair`]
//!   checks that link and the namespaces before a test opens a socket. It
//!   trusts no command from the environment: it enters the CLI's namespace
//!   with a fixed `nsenter` invocation, by the PID that holds it.
//! - On macOS the CLI runs under `sandbox-exec` with
//!   `scripts/localhost-only.sb`, which lets it send only to 127.0.0.1.
//!   [`sandbox`] checks once that the sandbox refuses a send to 127.0.0.2,
//!   which the kernel keeps on this host anyway, while it allows the same
//!   send to 127.0.0.1.
//!
//! Other systems have neither, so the tests that need them fail there.

#![allow(dead_code)]

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::OnceLock;

/// The variable in which `scripts/netns-run.sh` names the process that holds
/// the CLI's network namespace.
const CLI_PID: &str = "OBSERVERIP_NETNS_CLI_PID";
/// The test peer's end of the veth link, in the namespace where
/// `scripts/netns-run.sh` runs its command.
const COMMAND_LINK: &str = "peer0";
/// The CLI's end of the veth link, in the CLI's namespace.
const CLI_LINK: &str = "cli0";

/// The CLI's network namespace from `scripts/netns-run.sh`, after
/// [`require_isolated_pair`] checked it and this test's own.
#[derive(Debug)]
pub struct IsolatedPair {
    cli_pid: u32,
}

impl IsolatedPair {
    /// The command prefix that runs a program in the CLI's namespace.
    pub fn cli_prefix(&self) -> Vec<String> {
        nsenter(self.cli_pid)
    }
}

fn nsenter(pid: u32) -> Vec<String> {
    ["nsenter", "--target", &pid.to_string(), "--net", "--"]
        .map(String::from)
        .to_vec()
}

/// Fails unless this test runs in the namespace pair of `scripts/netns-run.sh`:
/// this namespace has only loopback and `peer0`, the CLI's has only loopback
/// and `cli0`, the two are the ends of one veth link, the namespaces differ,
/// and neither has a default route.
///
/// # Panics
///
/// When any of that does not hold, or the checks cannot run.
pub fn require_isolated_pair() -> IsolatedPair {
    let pid: u32 = env::var(CLI_PID)
        .ok()
        .and_then(|pid| pid.parse().ok())
        .unwrap_or_else(|| panic!("{}: {CLI_PID} names no process", guidance()));
    let own = fs::read_link("/proc/self/ns/net")
        .unwrap_or_else(|error| panic!("{}: this namespace ({error})", guidance()));
    let cli = fs::read_link(format!("/proc/{pid}/ns/net"))
        .unwrap_or_else(|error| panic!("{}: process {pid}'s namespace ({error})", guidance()));
    assert_ne!(own, cli, "{}: the CLI's namespace is this one", guidance());
    let prefix = nsenter(pid);
    let own_links = parse_links(&run(&[], &["ip", "-o", "-d", "link", "show"]))
        .unwrap_or_else(|error| panic!("{}: this namespace: {error}", guidance()));
    let cli_links = parse_links(&run(&prefix, &["ip", "-o", "-d", "link", "show"]))
        .unwrap_or_else(|error| panic!("{}: the CLI's namespace: {error}", guidance()));
    if let Err(error) = check_pair(&own_links, &cli_links) {
        panic!("{}: {error}", guidance());
    }
    for (namespace, prefix) in [("this namespace", &[][..]), ("the CLI's", &prefix[..])] {
        for family in ["-4", "-6"] {
            let routes = run(prefix, &["ip", family, "route", "show", "default"]);
            assert!(
                routes.trim().is_empty(),
                "{}: {namespace} has a default route: {routes}",
                guidance()
            );
        }
    }
    IsolatedPair { cli_pid: pid }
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
    String::from_utf8(output.stdout).expect("UTF-8 from ip")
}

/// One link from `ip -o -d link show`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Link {
    index: u32,
    name: String,
    /// The index after `@if`: a veth link's peer, in the peer's namespace.
    peer: Option<u32>,
    loopback: bool,
    veth: bool,
}

/// Every link in `ip -o -d link show` output, such as
/// `3: peer0@if2: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 ... \    veth ...`.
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
        .collect();
    Some(Link {
        index: index.parse().ok()?,
        name: name.to_owned(),
        peer,
        loopback: words.contains(&"link/loopback"),
        veth: words.contains(&"veth"),
    })
}

/// Checks that `own` holds only loopback and `peer0`, `cli` only loopback and
/// `cli0`, and that `peer0` and `cli0` are veth links that name each other.
fn check_pair(own: &[Link], cli: &[Link]) -> Result<(), String> {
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
    Ok(())
}

/// A destination that the kernel keeps on loopback (127.0.0.0/8, RFC 1122
/// §3.2.1.3) and that the sandbox profile does not count as `localhost`.
const CONTAINED_PROBE: &str = "127.0.0.2";

/// The command prefix that runs `cli` sandboxed to loopback with the profile
/// in `repository`, after checking once that the sandbox refuses a send that
/// the kernel would keep on this host anyway:
///
/// 1. `route` must send 127.0.0.2 to `lo0`, so even a send that the sandbox
///    let through stays on this host.
/// 2. `discover --broadcast 127.0.0.1` must succeed in the sandbox, which shows
///    that binding the Search port, allowing broadcasts and sending all work.
/// 3. `discover --broadcast 127.0.0.2` must fail with only the error of a send
///    the sandbox refused. It differs from step 2 only in its destination, so
///    the refusal came from the send.
///
/// Step 2 sends to UDP 25122 on 127.0.0.1, so take the test port lock first.
///
/// # Panics
///
/// When any step fails, or the sandbox cannot start.
pub fn sandbox(repository: &Path, cli: &Path) -> Vec<String> {
    static CHECKED: OnceLock<Result<(), String>> = OnceLock::new();
    let profile = repository.join("scripts/localhost-only.sb");
    let prefix = vec![
        "sandbox-exec".to_owned(),
        "-f".to_owned(),
        profile.to_str().expect("UTF-8 path").to_owned(),
    ];
    let checked = CHECKED.get_or_init(|| check_sandbox(&prefix, cli));
    if let Err(error) = checked {
        panic!("{error}");
    }
    prefix
}

fn check_sandbox(prefix: &[String], cli: &Path) -> Result<(), String> {
    let route = Command::new("route")
        .args(["-n", "get", CONTAINED_PROBE])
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
    let discover = |destination: &str| -> Result<Output, String> {
        Command::new(&prefix[0])
            .args(&prefix[1..])
            .arg(cli)
            .args(["discover", "--broadcast", destination])
            .output()
            .map_err(|error| format!("running sandbox-exec: {error}"))
    };
    let allowed = discover("127.0.0.1")?;
    if !allowed.status.success() || !allowed.stderr.is_empty() {
        return Err(format!(
            "the sandboxed CLI could not search 127.0.0.1, so a refusal would prove nothing: {allowed:?}"
        ));
    }
    let refused = discover(CONTAINED_PROBE)?;
    if refused.status.code() != Some(1)
        || !refused.stdout.is_empty()
        || refused.stderr != b"ObserverIP discovery failed (Operation not permitted (os error 1))\n"
    {
        return Err(format!(
            "the sandbox did not refuse a send to {CONTAINED_PROBE}: {refused:?}"
        ));
    }
    Ok(())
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

    fn pair(own: &str, cli: &str) -> Result<(), String> {
        check_pair(&parse_links(own)?, &parse_links(cli)?)
    }

    #[test]
    fn accepts_the_pair_netns_run_makes() {
        let links = parse_links(OWN).expect("links");
        assert_eq!(links[1].name, "peer0");
        assert_eq!((links[1].index, links[1].peer), (3, Some(2)));
        assert!(links[0].loopback && links[1].veth);
        pair(OWN, CLI).expect("the netns-run.sh pair");
    }

    #[test]
    fn refuses_an_empty_or_unreadable_listing() {
        assert!(parse_links("").is_err());
        assert!(parse_links("garbage\n").is_err());
        assert!(parse_links("2: peer0@NONE: <BROADCAST> mtu 1500\n").is_err());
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
}

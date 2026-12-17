//! Keeps the real `observerip` binary off every real network in tests that
//! make it send packets, so that a test that loses its `--broadcast` cannot
//! reach a module on the LAN.
//!
//! - On Linux the tests run under `scripts/netns-run.sh`. Each check looks at
//!   the interfaces that are up rather than trusting an environment variable.
//! - On macOS the CLI runs under `sandbox-exec` with
//!   `scripts/localhost-only.sb`, which lets it send only to this host's
//!   loopback. Before the first use, a check confirms that the sandbox refuses
//!   a send elsewhere.
//!
//! Other systems have neither, so the tests that need them fail there.

#![allow(dead_code)]

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

/// The interfaces that may be up in the namespace where `netns-run.sh` runs
/// its command: loopback and the test peer's end of the veth link.
pub const COMMAND_INTERFACES: &[&str] = &["lo", "peer0"];
/// The interfaces that may be up in the CLI's namespace from `netns-run.sh`.
pub const CLI_INTERFACES: &[&str] = &["lo", "cli0"];

/// Fails unless running `prefix` (empty for this process) lands in a network
/// namespace where only `allowed` interfaces are up.
///
/// # Panics
///
/// When `ip` cannot run, or another interface is up.
pub fn require_namespace(prefix: &[String], allowed: &[&str]) {
    let mut command = match prefix.split_first() {
        Some((program, args)) => {
            let mut command = Command::new(program);
            command.args(args).arg("ip");
            command
        }
        None => Command::new("ip"),
    };
    let output = command
        .args(["-o", "link", "show", "up"])
        .output()
        .unwrap_or_else(|error| panic!("{} ({error})", guidance()));
    assert!(output.status.success(), "{} ({output:?})", guidance());
    let listing = String::from_utf8_lossy(&output.stdout);
    let up = interfaces_up(&listing);
    let unexpected: Vec<&str> = up
        .iter()
        .copied()
        .filter(|name| !allowed.contains(name))
        .collect();
    assert!(
        unexpected.is_empty(),
        "{}: interfaces {unexpected:?} are up in {}",
        guidance(),
        if prefix.is_empty() {
            "this test's network namespace".to_owned()
        } else {
            format!("the namespace of {prefix:?}")
        }
    );
}

/// The names in `ip -o link show up` output, such as `peer0` from
/// `2: peer0@if3: <BROADCAST,MULTICAST,UP,LOWER_UP> ...`.
fn interfaces_up(listing: &str) -> Vec<&str> {
    listing
        .lines()
        .filter_map(|line| line.split(": ").nth(1))
        .map(|name| name.split('@').next().unwrap_or(name))
        .collect()
}

/// The command prefix that runs `cli` sandboxed to loopback with the profile
/// in `repository`, after checking once that the sandbox refuses a send to
/// 192.0.2.255. That is TEST-NET-1 (RFC 5737), where no module can be, so a
/// sandbox that failed the check has sent nothing to one.
///
/// # Panics
///
/// When the sandbox lets that send through, or cannot start.
pub fn sandbox(repository: &Path, cli: &Path) -> Vec<String> {
    static CHECKED: OnceLock<Result<(), String>> = OnceLock::new();
    let profile = repository.join("scripts/localhost-only.sb");
    let prefix = vec![
        "sandbox-exec".to_owned(),
        "-f".to_owned(),
        profile.to_str().expect("UTF-8 path").to_owned(),
    ];
    let checked = CHECKED.get_or_init(|| {
        let output = Command::new(&prefix[0])
            .args(&prefix[1..])
            .arg(cli)
            .args(["discover", "--broadcast", "192.0.2.255"])
            .output()
            .map_err(|error| format!("running sandbox-exec: {error}"))?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.code() == Some(1) && stderr.contains("Operation not permitted") {
            Ok(())
        } else {
            Err(format!(
                "the sandbox did not refuse a send to 192.0.2.255: {output:?}"
            ))
        }
    });
    if let Err(error) = checked {
        panic!("{error}");
    }
    prefix
}

fn guidance() -> &'static str {
    "tests that make the CLI send packets run only in an isolated network namespace: \
     on Linux run them under scripts/netns-run.sh"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_interface_names_from_ip_link() {
        let listing = "1: lo: <LOOPBACK,UP,LOWER_UP> mtu 65536 qdisc noqueue\n\
                       2: peer0@if3: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500\n";
        assert_eq!(interfaces_up(listing), ["lo", "peer0"]);
    }
}

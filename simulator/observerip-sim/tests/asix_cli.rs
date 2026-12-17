//! The workspace's `observerip` CLI against `observerip-sim` running the stock
//! 4.6.2 image, both as real processes talking over host UDP sockets.
//!
//! The simulator's virtual LAN mirrors 198.18.0.0/24 (RFC 2544), so that
//! nothing reaches a real LAN: its router is 198.18.0.1 and the module leases
//! 198.18.0.100. The CLI needs both as host addresses, because it sends the
//! Upgrade trigger to the address in the module's Search reply and gives the
//! module its own address as the TFTP server. On macOS add them once per boot:
//!
//! ```text
//! sudo ifconfig lo0 alias 198.18.0.1/32
//! sudo ifconfig lo0 alias 198.18.0.100/32
//! ```
//!
//! The tests require OBSERVERIP_FIRMWARE naming the vendor image. They use
//! the CLI's fixed ports, so they take turns. The update test binds UDP 69 on
//! 198.18.0.1, as the CLI does on `--host-ip`, which macOS allows only to root.
//! To run it there, build this test binary and the CLI first, then run the test
//! binary as root with OBSERVERIP_CLI naming the CLI, so that no Cargo runs as
//! root.

use std::io::{BufRead, BufReader, Read};
use std::net::{Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

#[path = "support/stock.rs"]
mod stock;

const ROUTER: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 1);
const MODULE: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 100);
const MODULE_MAC: &str = "00:0E:C6:00:00:01";
/// The console line the image prints once its services are up.
const READY: &str = "init_parameter_rf31 OK!";
/// Wall time the simulator may take to boot the image and lease its address.
const BOOT_LIMIT: Duration = Duration::from_secs(120);

/// One test at a time: they all bind the same host ports.
fn take_turn() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Fails unless the mirror's addresses belong to this host.
fn require_host_addresses() {
    for address in [ROUTER, MODULE] {
        if let Err(error) = UdpSocket::bind((address, 0)) {
            panic!(
                "{address} is not a host address ({error}). On macOS run:\n  \
                 sudo ifconfig lo0 alias {ROUTER}/32\n  \
                 sudo ifconfig lo0 alias {MODULE}/32\n\
                 On Linux add them to lo in a network namespace of your own (unshare -rn)."
            );
        }
    }
}

/// The CLI that OBSERVERIP_CLI names, or else one built into a target
/// directory of its own, so that the nested Cargo does not wait on the lock of
/// the build running this test.
fn cli() -> &'static Path {
    static CLI: OnceLock<PathBuf> = OnceLock::new();
    CLI.get_or_init(|| {
        if let Some(path) = std::env::var_os("OBSERVERIP_CLI") {
            return PathBuf::from(path);
        }
        let target = Path::new(env!("CARGO_TARGET_TMPDIR")).join("observerip-cli");
        let profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        let mut build = Command::new(env!("CARGO"));
        build
            .args(["build", "--quiet", "--locked", "--bin", "observerip"])
            .args(["--package", "ambient-weather-observerip-firmware-updater"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("CARGO_TARGET_DIR", &target);
        if profile == "release" {
            build.arg("--release");
        }
        let status = build.status().expect("running cargo");
        assert!(status.success(), "building the CLI: {status}");
        target
            .join(profile)
            .join(format!("observerip{}", std::env::consts::EXE_SUFFIX))
    })
}

/// A child process whose output threads collect, killed when dropped.
struct Process {
    name: &'static str,
    child: Child,
    stdout: Arc<Mutex<String>>,
    stderr: Arc<Mutex<String>>,
}

impl Process {
    fn spawn(name: &'static str, command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("starting {name}: {error}"));
        let stdout = collect(child.stdout.take().expect("stdout"));
        let stderr = collect(child.stderr.take().expect("stderr"));
        Self {
            name,
            child,
            stdout,
            stderr,
        }
    }

    fn stdout(&self) -> String {
        self.stdout
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn stderr(&self) -> String {
        self.stderr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Waits until `done` holds for the output, failing after `limit`.
    fn wait_for(&mut self, what: &str, limit: Duration, done: impl Fn(&str, &str) -> bool) {
        let end = Instant::now() + limit;
        loop {
            if done(&self.stdout(), &self.stderr()) {
                return;
            }
            let exited = self.child.try_wait().expect("polling the child");
            assert!(
                exited.is_none() && Instant::now() < end,
                "{} gave no {what} (exit: {exited:?}) {}",
                self.name,
                self.report()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_stderr(&mut self, line: &str, limit: Duration) {
        self.wait_for(&format!("{line:?}"), limit, |_, stderr| {
            stderr.contains(line)
        });
    }

    /// Waits for the process to exit, failing after `limit`.
    fn exit(&mut self, limit: Duration) -> ExitStatus {
        let end = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait().expect("polling the child") {
                // Let the output threads take the last bytes.
                thread::sleep(Duration::from_millis(50));
                return status;
            }
            assert!(
                Instant::now() < end,
                "{} did not exit {}",
                self.name,
                self.report()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn report(&self) -> String {
        format!(
            "\n--- {} stdout ---\n{}\n--- {} stderr ---\n{}",
            self.name,
            self.stdout(),
            self.name,
            self.stderr()
        )
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn collect(stream: impl Read + Send + 'static) -> Arc<Mutex<String>> {
    let text = Arc::new(Mutex::new(String::new()));
    let sink = Arc::clone(&text);
    thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        while reader
            .read_until(b'\n', &mut line)
            .is_ok_and(|read| read > 0)
        {
            sink.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_str(&String::from_utf8_lossy(&line));
            line.clear();
        }
    });
    text
}

/// The simulator on the 198.18.0.0/24 mirror, booted until the module holds
/// its lease and its services are up.
fn simulator(firmware: &Path) -> Process {
    let mut simulator = Process::spawn(
        "observerip-sim",
        Command::new(env!("CARGO_BIN_EXE_observerip-sim"))
            .arg("run")
            .arg(firmware)
            .args(["--lan", &format!("{ROUTER}/24")])
            .args(["--mac", &MODULE_MAC.replace(':', "-")])
            .args(["--forward-udp", &format!("{MODULE}:25122:25122:broadcast")])
            .args(["--forward-udp", &format!("{MODULE}:25124:25124")]),
    );
    simulator.wait_for("lease and services", BOOT_LIMIT, |console, events| {
        console.contains(READY) && events.contains(&format!("leased {MODULE} to"))
    });
    simulator
}

#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE and the 198.18.0.1 and 198.18.0.100 host addresses"]
fn the_cli_discovers_the_simulated_module() {
    let _turn = take_turn();
    require_host_addresses();
    let (firmware, _) = stock::firmware();
    let mut simulator = simulator(&firmware);

    let mut discover = Process::spawn(
        "observerip discover",
        Command::new(cli()).args(["discover", "--broadcast", &MODULE.to_string()]),
    );
    let status = discover.exit(Duration::from_secs(30));
    assert!(status.success(), "{status} {}", discover.report());
    assert_eq!(
        discover.stdout(),
        format!("{MODULE_MAC}\t{MODULE}\t\n"),
        "the image's reply names no device {}",
        discover.report()
    );
    assert_eq!(discover.stderr(), "");

    // The Search went to the module as a broadcast, and its broadcast reply
    // came back. The output thread may still hold the last lines.
    let limit = Duration::from_secs(1);
    simulator.wait_for_stderr("to module port 25122 as a broadcast", limit);
    simulator.wait_for_stderr(", which the module broadcast", limit);
}

/// Fails unless this process may bind UDP 69 on the router address, as the
/// CLI does on `--host-ip`. macOS allows that only to root, for any address but
/// the wildcard.
fn require_tftp_port() {
    if let Err(error) = UdpSocket::bind((ROUTER, 69)) {
        panic!(
            "binding {ROUTER}:69 failed ({error}). The CLI binds its TFTP listener on \
             --host-ip like both vendor apps, which on macOS needs root. Run this test \
             as root, or on Linux in a network namespace of your own (unshare -rn)."
        );
    }
}

#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE, the 198.18.0.x host addresses and UDP 69 on 198.18.0.1"]
fn the_cli_trigger_reboots_the_simulated_module_without_a_read_request() {
    let _turn = take_turn();
    require_host_addresses();
    require_tftp_port();
    let (firmware, _) = stock::firmware();
    let mut simulator = simulator(&firmware);

    let mut update = Process::spawn(
        "observerip update",
        Command::new(cli())
            .args(["update", "--host-ip", &ROUTER.to_string()])
            .args(["--mac", MODULE_MAC, "--broadcast", &MODULE.to_string()])
            .arg(&firmware),
    );
    update.wait_for_stderr(
        &format!("Waiting for the first TFTP read request on {ROUTER}:69"),
        Duration::from_secs(30),
    );
    let limit = Duration::from_secs(10);
    simulator.wait_for_stderr(
        &format!("datagram of 164 bytes from {ROUTER}:25125 to module port 25124"),
        limit,
    );
    // The image echoes the request with identifier 0x06 to the sender.
    simulator.wait_for_stderr(
        &format!("datagram of 164 bytes from module port 25124 to {ROUTER}:25125"),
        limit,
    );
    simulator.wait_for_stderr("observerip-sim: software reboot after", limit);

    // The built-in shim has no loader: the image comes straight back up and
    // asks nobody for firmware.
    simulator.wait_for("services after the reboot", BOOT_LIMIT, |console, _| {
        console.matches(READY).count() == 2
    });
    thread::sleep(Duration::from_secs(2));
    assert!(
        !update.stderr().contains("Received a read request"),
        "{}",
        update.report()
    );
    assert!(
        update.child.try_wait().expect("polling").is_none(),
        "the CLI keeps waiting {}",
        update.report()
    );
}

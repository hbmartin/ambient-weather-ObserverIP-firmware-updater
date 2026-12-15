mod asix;
mod cli;
mod firmware;
mod tftp;
mod udp;
mod update;

use std::env;
use std::error::Error;
use std::io::{self, Write};
use std::process::ExitCode;

use cli::Command;
use firmware::FirmwareImage;
use update::SelectedUpdate;

fn main() -> ExitCode {
    let command = match cli::parse(env::args_os().skip(1)) {
        Ok(command) => command,
        Err(error) => {
            let _ = writeln!(io::stderr(), "{error}\nRun observerip --help for usage.");
            return ExitCode::from(2);
        }
    };
    match run(command, &mut io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "{error}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command, output: &mut impl Write) -> Result<(), Box<dyn Error>> {
    match command {
        Command::Help(usage) => writeln!(output, "{}", usage.text())?,
        Command::Version => writeln!(output, "observerip {}", env!("CARGO_PKG_VERSION"))?,
        Command::Discover { broadcast } => {
            let devices = asix::discover(broadcast)
                .map_err(|error| format!("ObserverIP discovery failed ({error})"))?;
            if devices.is_empty() {
                writeln!(output, "No ObserverIP modules responded.")?;
            }
            for found in devices {
                let module = found.module;
                write!(
                    output,
                    "{}\t{}\t{}",
                    module.mac,
                    module.address,
                    module.display_name()
                )?;
                for address in found.other_addresses {
                    write!(output, "\talso advertised {address}")?;
                }
                writeln!(output)?;
            }
        }
        Command::Update {
            host_ip,
            mac,
            broadcast,
            firmware,
        } => {
            let image = FirmwareImage::load(&firmware)
                .map_err(|error| format!("reading firmware {} ({error})", firmware.display()))?;
            let devices = asix::discover(broadcast)
                .map_err(|error| format!("ObserverIP discovery failed ({error})"))?;
            let module = asix::select_module(&devices, mac)?;
            let session =
                SelectedUpdate::bind(host_ip, asix::UPGRADE_SOURCE_PORT, tftp::LISTEN_PORT)?;
            writeln!(
                io::stderr(),
                "Requesting update for {} at {}. Waiting for its TFTP read request on {host_ip}:{}. Press Ctrl-C to stop.",
                module.mac,
                module.address,
                tftp::LISTEN_PORT
            )?;
            session.transfer(
                module,
                asix::UPGRADE_DESTINATION_PORT,
                &image,
                tftp::Timing::STANDARD,
                &mut |event| {
                    // A progress line that fails to print must not interrupt the transfer.
                    let _ = writeln!(io::stderr(), "{}", describe(&event));
                },
            )?;
            writeln!(
                output,
                "Transfer complete. The module acknowledged all {} bytes.",
                image.bytes().len()
            )?;
            writeln!(
                output,
                "Press the reset button on the module. After it restarts, run observerip discover and check the firmware version in its web interface."
            )?;
        }
    }
    Ok(())
}

fn describe(event: &tftp::Event) -> String {
    match event {
        tftp::Event::ReadRequest { from, filename } => format!(
            "Received a read request from {from} for \"{}\".",
            filename.escape_debug()
        ),
        tftp::Event::SessionDropped {
            peer,
            block,
            send_error: Some(error),
        } => format!(
            "Dropped the TFTP session with {peer} at block {block}. A local send failed ({error}). Keep the module powered. Waiting for a new read request (Ctrl-C to stop)."
        ),
        tftp::Event::SessionDropped {
            peer,
            block,
            send_error: None,
        } => format!(
            "No TFTP acknowledgment for block {block} from {peer} before the session dropped. Keep the module powered. Waiting for a new read request (Ctrl-C to stop)."
        ),
        tftp::Event::PeerError {
            from,
            code,
            message,
        } => format!(
            "Received TFTP error {code} from {from} ({}). Keep the module powered. Waiting for a new read request (Ctrl-C to stop).",
            message.escape_debug()
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;

    #[test]
    fn reports_the_local_send_failure_with_its_block_and_destination() {
        let event = tftp::Event::SessionDropped {
            peer: "192.0.2.20:3000".parse().unwrap(),
            block: 7,
            send_error: Some("No route to host".into()),
        };
        let message = describe(&event);
        assert!(
            message.contains("with 192.0.2.20:3000 at block 7"),
            "{message}"
        );
        assert!(
            message.contains("A local send failed (No route to host)"),
            "{message}"
        );
    }

    #[test]
    fn escapes_peer_supplied_text() {
        let event = tftp::Event::PeerError {
            from: SocketAddr::from(([192, 0, 2, 20], 3000)),
            code: 1,
            message: "\x1b[2Jgone".into(),
        };
        let message = describe(&event);
        assert!(
            message.contains("from 192.0.2.20:3000 (\\u{1b}[2Jgone)"),
            "{message}"
        );
    }
}

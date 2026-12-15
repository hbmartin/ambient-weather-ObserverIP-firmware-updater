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
                "Requesting update for {} at {}. Waiting for the first TFTP read request on {host_ip}:{}. Press Ctrl-C to stop.",
                module.mac,
                module.address,
                tftp::LISTEN_PORT
            )?;
            let completion = session.transfer(
                module,
                asix::UPGRADE_DESTINATION_PORT,
                &image,
                tftp::Timing::STANDARD,
                &mut |event| {
                    // A progress line that fails to print must not interrupt the transfer.
                    let _ = writeln!(io::stderr(), "{}", describe(&event));
                },
            )?;
            report_transfer_completion(output, completion)?;
        }
    }
    Ok(())
}

fn report_transfer_completion(
    output: &mut impl Write,
    completion: tftp::TransferCompletion,
) -> io::Result<()> {
    writeln!(
        output,
        "Transfer complete for TFTP requester {}. Final acknowledgment from {}.",
        completion.requester, completion.acknowledged_by
    )?;
    writeln!(
        output,
        "Confirm the requester is the module you selected before pressing its reset button. After it restarts, run observerip discover and check the firmware version in its web interface."
    )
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
            "Dropped the TFTP session with {peer}. No accepted acknowledgment for block {block}. Keep the module powered. Waiting for a new read request (Ctrl-C to stop)."
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;

    #[test]
    fn reports_the_requester_and_final_ack_sender_before_conditional_reset_guidance() {
        let mut output = Vec::new();
        report_transfer_completion(
            &mut output,
            tftp::TransferCompletion {
                requester: "192.0.2.21:3000".parse().unwrap(),
                acknowledged_by: "192.0.2.21:4000".parse().unwrap(),
            },
        )
        .unwrap();

        let output = String::from_utf8(output).unwrap();
        assert!(
            output.starts_with(
                "Transfer complete for TFTP requester 192.0.2.21:3000. Final acknowledgment from 192.0.2.21:4000.\n"
            ),
            "{output}"
        );
        assert!(
            output.contains(
                "Confirm the requester is the module you selected before pressing its reset button."
            ),
            "{output}"
        );
    }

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
        let event = tftp::Event::ReadRequest {
            from: SocketAddr::from(([192, 0, 2, 20], 3000)),
            filename: "\x1b[2Jgone".into(),
        };
        let message = describe(&event);
        assert!(
            message.contains("from 192.0.2.20:3000 for \"\\u{1b}[2Jgone\""),
            "{message}"
        );
    }
}

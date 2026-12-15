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
                "Requesting update for {} at {}. Waiting for its TFTP read request on {host_ip}:{}.",
                module.mac,
                module.address,
                tftp::LISTEN_PORT
            )?;
            session.transfer(
                module,
                asix::UPGRADE_DESTINATION_PORT,
                &image,
                tftp::Timing::STANDARD,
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

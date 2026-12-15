use std::io;
use std::net::{Ipv4Addr, UdpSocket};

use crate::asix::Module;
use crate::firmware::FirmwareImage;
use crate::tftp::{self, Event, Timing};

pub(crate) struct SelectedUpdate {
    host: Ipv4Addr,
    trigger: UdpSocket,
    listener: UdpSocket,
    transfer: UdpSocket,
}

impl SelectedUpdate {
    pub(crate) fn bind(host: Ipv4Addr, trigger_port: u16, listen_port: u16) -> io::Result<Self> {
        Ok(Self {
            host,
            trigger: bind_socket(host, trigger_port, "ASIX upgrade source")?,
            listener: bind_socket(host, listen_port, "TFTP listener")?,
            transfer: bind_socket(host, 0, "TFTP transfer socket")?,
        })
    }

    pub(crate) fn transfer(
        self,
        module: &Module,
        destination_port: u16,
        firmware: &FirmwareImage,
        timing: Timing,
        on_event: &mut impl FnMut(Event),
    ) -> io::Result<()> {
        // A receiver can send its RRQ as soon as it processes the trigger.
        // The bound TFTP listener lets the kernel queue that first packet.
        self.trigger
            .send_to(
                &module.upgrade_request(self.host, firmware),
                (module.address, destination_port),
            )
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "sending the ASIX upgrade request to {} ({error})",
                        module.address
                    ),
                )
            })?;
        tftp::serve(
            &self.listener,
            self.transfer,
            module.address,
            firmware,
            timing,
            on_event,
        )
    }
}

fn bind_socket(host: Ipv4Addr, port: u16, purpose: &str) -> io::Result<UdpSocket> {
    UdpSocket::bind((host, port)).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("binding the {purpose} on {host} UDP port {port} ({error})"),
        )
    })
}

#[cfg(test)]
mod tests;

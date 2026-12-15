use std::ffi::OsString;
use std::fmt;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::str::FromStr;

use crate::asix::MacAddress;
use crate::udp;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Command {
    Help(Usage),
    Version,
    Discover {
        broadcast: Ipv4Addr,
    },
    Update {
        host_ip: Ipv4Addr,
        mac: MacAddress,
        broadcast: Ipv4Addr,
        firmware: PathBuf,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Usage {
    General,
    Discover,
    Update,
}

impl Usage {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::General => concat!(
                "Update firmware on an original Ambient Weather ObserverIP module.\n\n",
                "Usage\n",
                "  observerip discover [--broadcast IPV4]\n",
                "  observerip update --host-ip IPV4 --mac MAC [--broadcast IPV4] FIRMWARE\n\n",
                "Run observerip <command> --help for command options."
            ),
            Self::Discover => concat!(
                "Find ObserverIP modules on the local network.\n\n",
                "Usage\n  observerip discover [--broadcast IPV4]\n\n",
                "  --broadcast IPV4   Search destination (default 255.255.255.255)"
            ),
            Self::Update => concat!(
                "Trigger an update on a selected ObserverIP module and serve a local firmware image.\n",
                "The first TFTP read request starts the transfer. Replies must come from that requester's IP.\n\n",
                "Usage\n  observerip update --host-ip IPV4 --mac MAC [--broadcast IPV4] FIRMWARE\n\n",
                "  --host-ip IPV4     This computer's IPv4 address on the module's LAN\n",
                "  --mac MAC          MAC address on the label of the module to trigger\n",
                "  --broadcast IPV4   Search destination (default 255.255.255.255)\n",
                "  FIRMWARE           Path to the firmware image"
            ),
        }
    }
}

pub(crate) fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let Some(command) = args.next() else {
        return Ok(Command::Help(Usage::General));
    };
    let usage = match command.to_str() {
        Some("--help" | "-h") => return Ok(Command::Help(Usage::General)),
        Some("--version" | "-V") => return Ok(Command::Version),
        Some("discover") => Usage::Discover,
        Some("update") => Usage::Update,
        _ => return Err(format!("unknown command {command:?}")),
    };

    let mut broadcast = None;
    let mut host_ip = None;
    let mut mac = None;
    let mut firmware = None;
    let mut options = true;
    while let Some(arg) = args.next() {
        match arg.to_str().filter(|_| options) {
            Some("--help" | "-h") => return Ok(Command::Help(usage)),
            Some("--") => options = false,
            Some("--broadcast") => parse_option(&mut broadcast, "--broadcast", args.next())?,
            Some("--host-ip") if usage == Usage::Update => {
                parse_option(&mut host_ip, "--host-ip", args.next())?;
            }
            Some("--mac") if usage == Usage::Update => {
                parse_option(&mut mac, "--mac", args.next())?;
            }
            Some(flag) if flag.starts_with('-') => return Err(format!("unknown option {flag}")),
            _ if usage == Usage::Update && firmware.is_none() => {
                firmware = Some(PathBuf::from(arg))
            }
            _ => return Err(format!("unexpected argument {arg:?}")),
        }
    }

    let broadcast: Ipv4Addr = broadcast.unwrap_or(Ipv4Addr::BROADCAST);
    if broadcast.is_unspecified() || broadcast.is_multicast() {
        return Err("--broadcast requires an IPv4 unicast or broadcast destination".into());
    }
    if usage == Usage::Discover {
        return Ok(Command::Discover { broadcast });
    }

    let host_ip = host_ip.ok_or("update requires --host-ip IPV4")?;
    if !udp::is_unicast(host_ip) {
        return Err("--host-ip requires a local unicast IPv4 address".into());
    }
    Ok(Command::Update {
        host_ip,
        mac: mac.ok_or("update requires --mac MAC")?,
        broadcast,
        firmware: firmware.ok_or("update requires a firmware image path")?,
    })
}

fn parse_option<T: FromStr>(
    slot: &mut Option<T>,
    flag: &str,
    value: Option<OsString>,
) -> Result<(), String>
where
    T::Err: fmt::Display,
{
    if slot.is_some() {
        return Err(format!("specify {flag} once"));
    }
    let value = value.ok_or_else(|| format!("{flag} requires a value"))?;
    let value = value
        .to_str()
        .ok_or_else(|| format!("invalid value for {flag}"))?;
    *slot = Some(
        value
            .parse()
            .map_err(|error| format!("invalid {flag} value {value:?} ({error})"))?,
    );
    Ok(())
}

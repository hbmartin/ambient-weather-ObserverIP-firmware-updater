use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::str::FromStr;
use std::time::{Duration, Instant};

use crate::firmware::FirmwareImage;
use crate::udp;

pub(crate) const SEARCH_SOURCE_PORT: u16 = 25120;
pub(crate) const SEARCH_DESTINATION_PORT: u16 = 25122;
pub(crate) const UPGRADE_SOURCE_PORT: u16 = 25125;
pub(crate) const UPGRADE_DESTINATION_PORT: u16 = 25124;

const SIGNATURE: &[u8; 8] = b"ASIXXISA";
const SEARCH_REQUEST: &[u8; 9] = b"ASIXXISA\0";
const MESSAGE_TYPE: usize = 8;
// Both vendor apps put 5 here, and the 4.6.2 image dispatches 5 on UDP 25124
// to its Upgrade handler. Its Set, Reset and Reboot requests are 2, 8 and 11,
// so no single flipped bit turns an Upgrade request into one of them.
const UPGRADE_REQUEST: u8 = 0x05;
const SEARCH_COPIES: usize = 3;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(3);
const DEVICE_NAME: std::ops::Range<usize> = 0x0a..0x1a;
const DEVICE_MAC: std::ops::Range<usize> = 0x1a..0x20;
const DEVICE_IPV4: std::ops::Range<usize> = 0x22..0x26;
const HOST_IPV4: std::ops::Range<usize> = 0x20..0x24;
const FILENAME_OFFSET: usize = 0x24;
const UPGRADE_PACKET_LEN: usize = 164;

// The vendor apps send a zero-padded filename field starting at byte 0x24.
pub(crate) const MAX_FILENAME_LEN: usize = UPGRADE_PACKET_LEN - FILENAME_OFFSET - 1;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct MacAddress([u8; 6]);

impl MacAddress {
    fn is_unicast(self) -> bool {
        self.0 != [0; 6] && self.0[0] & 1 == 0
    }
}

impl FromStr for MacAddress {
    type Err = &'static str;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        const INVALID_MAC: &str = "expected six colon-separated MAC address octets";
        let mut octets = input.split(':');
        let mut bytes = [0; 6];
        for byte in &mut bytes {
            let octet = octets.next().ok_or(INVALID_MAC)?;
            if octet.len() != 2 || !octet.bytes().all(|digit| digit.is_ascii_hexdigit()) {
                return Err(INVALID_MAC);
            }
            *byte = u8::from_str_radix(octet, 16).map_err(|_| INVALID_MAC)?;
        }
        if octets.next().is_some() {
            return Err(INVALID_MAC);
        }
        let address = Self(bytes);
        if !address.is_unicast() {
            return Err("expected a unicast MAC address");
        }
        Ok(address)
    }
}

impl fmt::Display for MacAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, f] = self.0;
        write!(formatter, "{a:02X}:{b:02X}:{c:02X}:{d:02X}:{e:02X}:{f:02X}")
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Module {
    pub(crate) mac: MacAddress,
    pub(crate) address: Ipv4Addr,
    name: [u8; 16],
}

impl Module {
    pub(crate) fn from_search_reply(packet: &[u8]) -> Option<Self> {
        if packet.len() < DEVICE_IPV4.end || !packet.starts_with(SIGNATURE) {
            return None;
        }
        let name = packet[DEVICE_NAME].try_into().ok()?;
        let mac = MacAddress(packet[DEVICE_MAC].try_into().ok()?);
        let address = Ipv4Addr::from(<[u8; 4]>::try_from(&packet[DEVICE_IPV4]).ok()?);
        if !mac.is_unicast() || !udp::is_unicast(address) {
            return None;
        }
        Some(Self { mac, address, name })
    }

    pub(crate) fn display_name(&self) -> String {
        let name = self.name.split(|&byte| byte == 0).next().unwrap_or(&[]);
        String::from_utf8_lossy(name).escape_debug().to_string()
    }

    pub(crate) fn upgrade_request(
        &self,
        host_ip: Ipv4Addr,
        firmware: &FirmwareImage,
    ) -> [u8; UPGRADE_PACKET_LEN] {
        let mut packet = [0; UPGRADE_PACKET_LEN];
        packet[..SIGNATURE.len()].copy_from_slice(SIGNATURE);
        packet[MESSAGE_TYPE] = UPGRADE_REQUEST;
        packet[DEVICE_NAME].copy_from_slice(&self.name);
        packet[DEVICE_MAC].copy_from_slice(&self.mac.0);
        packet[HOST_IPV4].copy_from_slice(&host_ip.octets());
        let filename = firmware.filename().as_bytes();
        packet[FILENAME_OFFSET..FILENAME_OFFSET + filename.len()].copy_from_slice(filename);
        packet
    }
}

#[derive(Debug)]
pub(crate) struct DiscoveredModule {
    pub(crate) module: Module,
    pub(crate) other_addresses: Vec<Ipv4Addr>,
}

pub(crate) fn discover(destination: Ipv4Addr) -> io::Result<Vec<DiscoveredModule>> {
    // IP Tools uses a wildcard listener so discovery replies can arrive by broadcast.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, SEARCH_SOURCE_PORT))?;
    discover_on(
        &socket,
        SocketAddrV4::new(destination, SEARCH_DESTINATION_PORT),
        SEARCH_TIMEOUT,
    )
}

pub(crate) fn discover_on(
    socket: &UdpSocket,
    destination: SocketAddrV4,
    timeout: Duration,
) -> io::Result<Vec<DiscoveredModule>> {
    socket.set_broadcast(true)?;
    for _ in 0..SEARCH_COPIES {
        socket.send_to(SEARCH_REQUEST, destination)?;
    }

    let deadline = Instant::now() + timeout;
    let mut buffer = [0; 1024];
    let mut devices: BTreeMap<MacAddress, DiscoveredModule> = BTreeMap::new();
    while let Some((size, _)) = udp::receive_until(socket, &mut buffer, deadline)? {
        let Some(module) = Module::from_search_reply(&buffer[..size]) else {
            continue;
        };
        match devices.entry(module.mac) {
            Entry::Vacant(entry) => {
                entry.insert(DiscoveredModule {
                    module,
                    other_addresses: Vec::new(),
                });
            }
            Entry::Occupied(mut entry) => {
                let found = entry.get_mut();
                if found.module.address != module.address
                    && !found.other_addresses.contains(&module.address)
                {
                    found.other_addresses.push(module.address);
                }
            }
        }
    }
    Ok(devices.into_values().collect())
}

pub(crate) fn select_module(
    devices: &[DiscoveredModule],
    mac: MacAddress,
) -> Result<&Module, String> {
    let found = devices
        .iter()
        .find(|found| found.module.mac == mac)
        .ok_or_else(|| format!("no ObserverIP module responded for MAC {mac}"))?;
    let address = found.module.address;
    if let Some(other_address) = found.other_addresses.first() {
        return Err(format!(
            "MAC {mac} responded with conflicting addresses {address} and {other_address}"
        ));
    }
    if let Some(other) = devices.iter().find(|other| {
        other.module.mac != mac
            && (other.module.address == address || other.other_addresses.contains(&address))
    }) {
        return Err(format!(
            "MAC {mac} and MAC {} both advertised {address}",
            other.module.mac
        ));
    }
    Ok(&found.module)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(mac: [u8; 6], address: Ipv4Addr) -> DiscoveredModule {
        DiscoveredModule {
            module: Module {
                mac: MacAddress(mac),
                address,
                name: [0; 16],
            },
            other_addresses: Vec::new(),
        }
    }

    #[test]
    fn rejects_short_or_foreign_search_replies() {
        let mut packet = [0; 70];
        packet[..8].copy_from_slice(b"ASIXXISA");
        packet[26..32].copy_from_slice(&[0, 14, 198, 16, 32, 48]);
        packet[34..38].copy_from_slice(&[192, 168, 0, 15]);
        assert!(Module::from_search_reply(&packet[..37]).is_none());
        assert!(
            Module::from_search_reply(&packet[..38]).is_some(),
            "38 bytes end with the module's address"
        );
        assert!(Module::from_search_reply(&packet).is_some());
        packet[0] = 0;
        assert!(Module::from_search_reply(&packet).is_none());
    }

    #[test]
    fn rejects_search_replies_without_a_unicast_mac_and_address() {
        let with = |mac: [u8; 6], address: [u8; 4]| {
            let mut packet = SEARCH_REPLY_4_6_2.to_vec();
            packet[DEVICE_MAC].copy_from_slice(&mac);
            packet[DEVICE_IPV4].copy_from_slice(&address);
            Module::from_search_reply(&packet)
        };
        let (mac, address) = ([0, 14, 198, 0, 0, 1], [192, 168, 0, 100]);
        assert!(with(mac, address).is_some());
        assert!(
            with([1, 0, 94, 0, 0, 1], address).is_none(),
            "multicast MAC"
        );
        assert!(with([0; 6], address).is_none(), "zero MAC");
        assert!(with(mac, [255; 4]).is_none(), "broadcast address");
        assert!(with(mac, [224, 0, 0, 1]).is_none(), "multicast address");
        assert!(with(mac, [0; 4]).is_none(), "unspecified address");
    }

    #[test]
    fn lists_each_other_address_a_module_advertises_once() {
        let listener = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let replier = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        for last in [100, 101, 101, 100, 102] {
            let mut packet = SEARCH_REPLY_4_6_2.to_vec();
            packet[DEVICE_IPV4].copy_from_slice(&[192, 168, 0, last]);
            replier
                .send_to(&packet, listener.local_addr().unwrap())
                .unwrap();
        }
        let destination =
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, replier.local_addr().unwrap().port());
        let found = discover_on(&listener, destination, Duration::from_millis(300)).unwrap();
        let [found] = &found[..] else {
            panic!("one module: {found:?}");
        };
        assert_eq!(found.module.address, Ipv4Addr::new(192, 168, 0, 100));
        assert_eq!(
            found.other_addresses,
            [
                Ipv4Addr::new(192, 168, 0, 101),
                Ipv4Addr::new(192, 168, 0, 102)
            ]
        );
    }

    /// The 4.6.2 image's Search reply, captured in observerip-sim with MAC
    /// 00:0E:C6:00:00:01 in MACAR and the lease 192.168.0.100.
    const SEARCH_REPLY_4_6_2: &[u8] = include_bytes!("../tests/fixtures/search-reply-4.6.2.bin");

    #[test]
    fn reads_the_search_reply_of_the_4_6_2_image() {
        let module = Module::from_search_reply(SEARCH_REPLY_4_6_2).expect("a module");
        assert_eq!(module.mac.to_string(), "00:0E:C6:00:00:01");
        assert_eq!(module.address, Ipv4Addr::new(192, 168, 0, 100));
        assert_eq!(module.display_name(), "", "the image leaves the name empty");
    }

    /// The Upgrade request for that module, built byte by byte from the vendor
    /// apps' layout with host 192.168.0.1 and the 4.6.2 file name.
    const UPGRADE_REQUEST_4_6_2: &[u8] =
        include_bytes!("../tests/fixtures/upgrade-request-4.6.2.bin");

    #[test]
    fn builds_the_upgrade_request_for_the_4_6_2_image() {
        let module = Module::from_search_reply(SEARCH_REPLY_4_6_2).expect("a module");
        let firmware =
            FirmwareImage::new("WH26x2_v4.6.2_0xB064B0E2.bin".into(), vec![0]).expect("valid");
        let packet = module.upgrade_request(Ipv4Addr::new(192, 168, 0, 1), &firmware);
        assert_eq!(&packet[..], UPGRADE_REQUEST_4_6_2);
        assert_eq!(packet[MESSAGE_TYPE], 0x05);
        for other_request in [0x02_u8, 0x08, 0x0B] {
            assert!(
                (UPGRADE_REQUEST ^ other_request).count_ones() > 1,
                "{other_request:#04x} is one bit from an Upgrade request"
            );
        }
    }

    #[test]
    fn refuses_missing_or_ambiguous_update_targets() {
        let mac = MacAddress([0, 14, 198, 16, 32, 48]);
        let address = Ipv4Addr::new(192, 168, 0, 15);
        let mut first = module(mac.0, address);
        assert!(select_module(&[], mac).is_err());
        first.other_addresses.push(Ipv4Addr::new(192, 168, 0, 16));
        assert!(select_module(&[first], mac).is_err());
        assert!(
            select_module(
                &[
                    module(mac.0, address),
                    module([0, 14, 198, 16, 32, 49], address)
                ],
                mac
            )
            .is_err()
        );
    }

    #[test]
    fn accepts_exactly_six_hexadecimal_mac_octets() {
        let mac = "00:0e:c6:10:20:30".parse::<MacAddress>().unwrap();
        assert_eq!(mac.to_string(), "00:0E:C6:10:20:30");
        for invalid in [
            "00:0e:c6:10:20",
            "00:0e:c6:10:20:+0",
            "00:0e:c6:10:20:30:40",
            "ff:ff:ff:ff:ff:ff",
        ] {
            assert!(invalid.parse::<MacAddress>().is_err(), "accepted {invalid}");
        }
    }
}

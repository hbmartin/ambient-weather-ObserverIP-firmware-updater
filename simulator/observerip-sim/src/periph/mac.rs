//! The 10/100M Ethernet MAC behind MCIR and MDR (datasheet §4.15).
//!
//! The MAC filters frames from the wire by destination address (§4.15.2) and
//! holds the ones it accepts in its 8 KB receive buffer, 32 pages of 256 bytes,
//! until the TOE moves them into xDATA. Each frame occupies its 8 status bytes, the
//! frame and its 4-byte CRC (Figure 120). When the buffer cannot take a frame and
//! MSMR enables full-duplex transmit flow control, the MAC pauses its link
//! partner, so the frame waits on the wire. Otherwise the MAC drops it.
//!
//! Transmitted frames go to the wire padded to 60 bytes (§4.15.3); the virtual
//! switch has no use for the CRC.
//!
//! Every 200 ms the MAC samples the embedded PHY's link and records a change in
//! WPLS, which raises INT4 when PLCIE enables it (p.206). The secondary PHY, an
//! external MII PHY, is not fitted, so its link stays down.
//!
//! The packet buffer debug path (RTSCR and RTSDR) is not modeled: starting an
//! access stops the run. The wakeup registers only store their values, because
//! the power modes that use them stop the run too.

use std::collections::VecDeque;

use crate::board::{Fault, SystemClock};
use crate::periph::indirect::{Command, Window};

/// MAC command index register.
pub const MCIR: u8 = 0xB6;
/// MAC data register.
pub const MDR: u8 = 0xB7;

const RTSCR: u8 = 0x00;
const RTSDR: u8 = 0x02;
const RCR: u8 = 0x0A;
const IPGCR: u8 = 0x0C;
const MACAR: u8 = 0x10;
const MFA: u8 = 0x16;
const TR: u8 = 0x1E;
const MSMR: u8 = 0x20;
const PCR: u8 = 0x22;
const SPWIE: u8 = 0x24;
const PLCIE: u8 = 0x26;
const WPLS: u8 = 0x28;

/// The registers of Table 41, by index and width in bytes.
const REGISTERS: [(u8, usize); 21] = [
    (RTSCR, 2),
    (RTSDR, 8),
    (RCR, 1),
    (IPGCR, 3),
    (MACAR, 6),
    (MFA, 8),
    (TR, 1),
    (MSMR, 1),
    (PCR, 1),
    (SPWIE, 1),
    (PLCIE, 1),
    (WPLS, 1),
    (0x30, 1), // WFCR
    (0x32, 4), // WFBM0
    (0x36, 2), // WFCRC0
    (0x38, 1), // WFOS0
    (0x3A, 1), // WFLB0
    (0x40, 4), // WFBM1
    (0x44, 2), // WFCRC1
    (0x46, 1), // WFOS1
    (0x48, 1), // WFLB1
];
const FILE_SIZE: usize = 0x49;

/// RTSCR.GO, in the register's high byte.
const RTSCR_GO: u8 = 1 << 6;

const RCR_PRO: u8 = 1 << 0;
const RCR_AMALL: u8 = 1 << 1;
const RCR_AB: u8 = 1 << 3;
const RCR_AM: u8 = 1 << 4;
const RCR_AP: u8 = 1 << 5;
const RCR_SO: u8 = 1 << 7;
/// RCR after reset: AC, AM and AB.
const RCR_RESET: u8 = 0x58;

/// IPGCR after reset, LSB first: 0x12_0C_95.
const IPGCR_RESET: [u8; 3] = [0x95, 0x0C, 0x12];

const MSMR_RE: u8 = 1 << 2;
const MSMR_TFC: u8 = 1 << 4;
const MSMR_FD: u8 = 1 << 5;
/// MSMR after reset: RFC, PS, FD and TFC.
const MSMR_RESET: u8 = 0xF0;

const PCR_PSEL: u8 = 1 << 0;
const PCR_IPRL: u8 = 1 << 2;
/// PCR after reset: embedded PHY selected and running.
const PCR_RESET: u8 = 0x07;

/// TR.LDRND is the only TR bit software stores; CRC_ER and ABORT report events
/// the virtual wire never produces.
const TR_LDRND: u8 = 1 << 0;

const PLCIE_PRIMARY: u8 = 1 << 0;

const WPLS_PPLSCR: u8 = 1 << 0;
const WPLS_PPLSR: u8 = 1 << 1;

/// Receive buffer pages (§4.15.4).
const RX_PAGES: usize = 32;
const PAGE: usize = 256;
/// Status bytes ahead of each frame in the packet buffer (Figure 120).
const FRAME_STATUS: usize = 8;
const CRC_LEN: usize = 4;
/// The shortest frame on the wire without its CRC (§4.15.3).
pub const MIN_FRAME: usize = 60;
/// The longest untagged frame without its CRC.
pub const MAX_FRAME: usize = 1514;

const PAUSE_TYPE: [u8; 2] = [0x88, 0x08];

/// How often the MAC samples the PHY link status (p.206).
const LINK_POLL_MS: u64 = 200;

/// What became of a frame offered to the MAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// The MAC stored it for the TOE.
    Accepted,
    /// The MAC is not receiving, the link is down, the address filter rejected
    /// it, or the buffer overflowed: the frame is gone.
    Dropped,
    /// Flow control paused the link partner: offer the frame again later.
    Paused,
}

/// The Ethernet MAC: its registers, receive buffer and link monitor.
#[derive(Debug, Clone)]
pub struct Mac {
    file: [u8; FILE_SIZE],
    window: Window,
    received: VecDeque<Vec<u8>>,
    received_pages: usize,
    transmitted: Vec<Vec<u8>>,
    /// The primary link as last sampled, which WPLS.PPLSR reports.
    sampled_link: bool,
    link_changed: bool,
    /// Clocks since the last link sample.
    link_clocks: u64,
}

impl Default for Mac {
    fn default() -> Self {
        Self::new()
    }
}

impl Mac {
    /// The MAC after reset. MACAR reads 0 because no configuration EEPROM loads it.
    #[must_use]
    pub fn new() -> Self {
        let mut file = [0; FILE_SIZE];
        file[usize::from(RCR)] = RCR_RESET;
        file[usize::from(IPGCR)..usize::from(IPGCR) + 3].copy_from_slice(&IPGCR_RESET);
        file[usize::from(MSMR)] = MSMR_RESET;
        file[usize::from(PCR)] = PCR_RESET;
        Self {
            file,
            window: Window::default(),
            received: VecDeque::new(),
            received_pages: 0,
            transmitted: Vec::new(),
            sampled_link: false,
            link_changed: false,
            link_clocks: 0,
        }
    }

    /// Reads MDR.
    pub fn read_data(&mut self) -> u8 {
        self.window.read_data()
    }

    /// Writes MDR.
    pub fn write_data(&mut self, value: u8) {
        self.window.write_data(value);
    }

    /// Writes MCIR: reads or writes the selected register.
    ///
    /// # Errors
    ///
    /// Returns [`Fault::Unmodeled`] for an index outside Table 41, for more bytes
    /// than the register holds, and for a packet buffer debug access.
    pub fn write_command(&mut self, index: u8) -> Result<(), Fault> {
        match self.window.command(index) {
            Command::Abort => Ok(()),
            Command::Read { index } => {
                let width = width(index)?;
                let start = usize::from(index);
                let mut bytes = [0; 8];
                bytes[..width].copy_from_slice(&self.file[start..start + width]);
                match index {
                    TR => bytes[0] &= TR_LDRND,
                    WPLS => bytes[0] = self.read_wpls(),
                    _ => {}
                }
                self.window.load(&bytes[..width]);
                Ok(())
            }
            Command::Write { index, bytes } => {
                let width = width(index)?;
                if bytes.len() > width {
                    return Err(Fault::Unmodeled {
                        what: "MDR bytes beyond the MAC register",
                        address: u32::from(index),
                    });
                }
                if index == WPLS {
                    // WPLS only reports status.
                    return Ok(());
                }
                let start = usize::from(index);
                self.file[start..start + bytes.len()].copy_from_slice(&bytes);
                match index {
                    RTSCR if self.file[start + 1] & RTSCR_GO != 0 => Err(Fault::Unmodeled {
                        what: "MAC packet buffer debug access",
                        address: u32::from(index),
                    }),
                    RCR if self.file[start] & RCR_SO == 0 => {
                        // Stopping the MAC resets its packet buffer.
                        self.received.clear();
                        self.received_pages = 0;
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
        }
    }

    fn read_wpls(&mut self) -> u8 {
        let mut wpls = 0;
        if std::mem::take(&mut self.link_changed) {
            wpls |= WPLS_PPLSCR;
        }
        if self.sampled_link {
            wpls |= WPLS_PPLSR;
        }
        wpls
    }

    fn register(&self, index: u8) -> u8 {
        self.file[usize::from(index)]
    }

    /// Whether PCR keeps the embedded PHY out of reset.
    #[must_use]
    pub fn phy_running(&self) -> bool {
        self.register(PCR) & PCR_IPRL != 0
    }

    /// Whether frames pass between the MAC and the wire: the embedded PHY is
    /// selected, running and linked.
    fn carrier(&self, phy_link: bool) -> bool {
        self.register(PCR) & PCR_PSEL != 0 && self.phy_running() && phy_link
    }

    /// Loads MACAR with the MAC address `address`, given in the order its
    /// octets go on the wire, as the configuration EEPROM's Node ID does after a
    /// hardware reset (Table 6).
    pub fn set_address(&mut self, address: [u8; 6]) {
        let start = usize::from(MACAR);
        let mut node_addr = address;
        node_addr.reverse();
        self.file[start..start + 6].copy_from_slice(&node_addr);
    }

    /// The MAC address in MACAR, in the order its octets go on the wire.
    ///
    /// NODE_ADDR 5, MACAR's most significant byte (bits 47:40), is the first
    /// octet. The datasheet's unicast filtering figure pairs NODE_ADDR 0 with the
    /// first octet instead, but the 4.6.2 image reads MACAR least significant
    /// byte first into the end of a buffer (`0x04B567`), sends that buffer from
    /// its start as its own address, and receives unicast frames on a real module
    /// without enabling RCR.PRO.
    #[must_use]
    pub fn address(&self) -> [u8; 6] {
        let start = usize::from(MACAR);
        let mut address = [0; 6];
        address.copy_from_slice(&self.file[start..start + 6]);
        address.reverse();
        address
    }

    /// Advances the link monitor by `clocks` system clocks. `phy_link` is the
    /// embedded PHY's link status.
    pub fn tick(&mut self, clocks: u64, clock: SystemClock, phy_link: bool) {
        let period = clock.hz() / 1000 * LINK_POLL_MS;
        self.link_clocks += clocks;
        if self.link_clocks < period {
            return;
        }
        self.link_clocks %= period;
        let link = self.phy_running() && phy_link;
        if link != self.sampled_link {
            self.sampled_link = link;
            self.link_changed = true;
        }
    }

    /// Whether the MAC requests INT4 (PISS1R.ETH_INT). The secondary PHY's link
    /// never changes, so only the primary link can raise it.
    #[must_use]
    pub fn interrupt_pending(&self) -> bool {
        self.register(PLCIE) & PLCIE_PRIMARY != 0 && self.link_changed
    }

    /// Offers a frame from the wire, without its CRC. `phy_link` is the embedded
    /// PHY's link status.
    pub fn receive(&mut self, frame: &[u8], phy_link: bool) -> Delivery {
        let receiving = self.register(RCR) & RCR_SO != 0 && self.register(MSMR) & MSMR_RE != 0;
        if !receiving || !self.carrier(phy_link) || !self.accepts(frame) {
            return Delivery::Dropped;
        }
        let pages = (FRAME_STATUS + frame.len() + CRC_LEN).div_ceil(PAGE);
        if self.received_pages + pages > RX_PAGES {
            let msmr = self.register(MSMR);
            return if msmr & (MSMR_TFC | MSMR_FD) == MSMR_TFC | MSMR_FD {
                Delivery::Paused
            } else {
                Delivery::Dropped
            };
        }
        self.received_pages += pages;
        self.received.push_back(frame.to_vec());
        Delivery::Accepted
    }

    /// The oldest frame in the receive buffer.
    #[must_use]
    pub fn received_frame(&self) -> Option<&[u8]> {
        self.received.front().map(Vec::as_slice)
    }

    /// Frees the oldest frame in the receive buffer once the TOE has stored it.
    pub fn pop_received_frame(&mut self) {
        if let Some(frame) = self.received.pop_front() {
            self.received_pages -= (FRAME_STATUS + frame.len() + CRC_LEN).div_ceil(PAGE);
        }
    }

    /// Sends a frame from the TOE to the wire, padding it to the minimum length.
    /// Without a link the frame is lost.
    ///
    /// # Errors
    ///
    /// Returns [`Fault::Unmodeled`] while RCR.SO stops the MAC (p.197): the
    /// datasheet does not say what becomes of a frame the TOE hands a stopped MAC.
    pub fn transmit(&mut self, mut frame: Vec<u8>, phy_link: bool) -> Result<(), Fault> {
        if self.register(RCR) & RCR_SO == 0 {
            return Err(Fault::Unmodeled {
                what: "transmit while RCR.SO stops the Ethernet MAC",
                address: u32::from(RCR),
            });
        }
        if !self.carrier(phy_link) {
            return Ok(());
        }
        if frame.len() < MIN_FRAME {
            frame.resize(MIN_FRAME, 0);
        }
        self.transmitted.push(frame);
        Ok(())
    }

    /// Removes and returns the frames sent to the wire since the last call.
    pub fn take_transmitted(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.transmitted)
    }

    /// Applies the receive address filter (§4.15.2).
    fn accepts(&self, frame: &[u8]) -> bool {
        let Some(destination) = frame.first_chunk::<6>() else {
            return false;
        };
        if frame.get(12..14) == Some(&PAUSE_TYPE[..]) {
            return false;
        }
        let rcr = self.register(RCR);
        if rcr & RCR_PRO != 0 {
            return true;
        }
        if destination == &[0xFF; 6] {
            return rcr & RCR_AB != 0;
        }
        if destination[0] & 1 != 0 {
            return rcr & RCR_AMALL != 0 || (rcr & RCR_AM != 0 && self.hash_hit(destination));
        }
        *destination == self.address() || (rcr & RCR_AP != 0 && self.hash_hit(destination))
    }

    fn hash_hit(&self, destination: &[u8; 6]) -> bool {
        let bit = usize::from(multicast_hash(destination));
        self.file[usize::from(MFA) + bit / 8] & (1 << (bit % 8)) != 0
    }
}

fn width(index: u8) -> Result<usize, Fault> {
    REGISTERS
        .iter()
        .find(|&&(start, _)| start == index)
        .map(|&(_, width)| width)
        .ok_or(Fault::Unmodeled {
            what: "Ethernet MAC register",
            address: u32::from(index),
        })
}

/// The Multicast Filter Array bit a destination address selects: the six most
/// significant bits of the CRC-32 generator after the last address bit (Figure 117).
fn multicast_hash(destination: &[u8; 6]) -> u8 {
    const POLYNOMIAL: u32 = 0x04C1_1DB7;
    let mut crc = u32::MAX;
    for &byte in destination {
        for bit in 0..8 {
            let carry = (crc >> 31) ^ u32::from((byte >> bit) & 1);
            crc <<= 1;
            if carry != 0 {
                crc ^= POLYNOMIAL;
            }
        }
    }
    u8::try_from(crc >> 26).expect("six bits")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(mac: &mut Mac, index: u8, bytes: &[u8]) {
        for &byte in bytes {
            mac.write_data(byte);
        }
        mac.write_command(index).expect("write");
    }

    fn read(mac: &mut Mac, index: u8, width: usize) -> Vec<u8> {
        mac.write_command(index).expect("select");
        (0..width).map(|_| mac.read_data()).collect()
    }

    /// A MAC receiving at 100 Mb/s full duplex, as the firmware leaves it.
    /// A started MAC whose MAC address is `address`, written to MACAR the
    /// way the image writes it: last octet first.
    fn receiving(address: [u8; 6]) -> Mac {
        let mut mac = Mac::new();
        let mut node_addr = address;
        node_addr.reverse();
        write(&mut mac, MACAR, &node_addr);
        assert_eq!(mac.address(), address);
        write(&mut mac, MSMR, &[MSMR_RESET | MSMR_RE]);
        write(&mut mac, RCR, &[RCR_SO | 0x40 | RCR_AB]);
        mac
    }

    fn frame(destination: [u8; 6], len: usize) -> Vec<u8> {
        let mut frame = vec![0; len];
        frame[..6].copy_from_slice(&destination);
        frame[12..14].copy_from_slice(&[0x08, 0x00]);
        frame
    }

    #[test]
    fn registers_reset_to_the_datasheet_values() {
        let mut mac = Mac::new();
        assert_eq!(read(&mut mac, RCR, 1), [RCR_RESET]);
        assert_eq!(read(&mut mac, IPGCR, 3), IPGCR_RESET);
        assert_eq!(read(&mut mac, MSMR, 1), [MSMR_RESET]);
        assert_eq!(read(&mut mac, PCR, 1), [PCR_RESET]);
        assert_eq!(read(&mut mac, MACAR, 6), [0; 6]);
    }

    #[test]
    fn multicast_hash_matches_the_datasheet_example() {
        // MFA description: DA 81 81 81 81 81 81 selects bit 0x1A.
        assert_eq!(multicast_hash(&[0x81; 6]), 0x1A);
    }

    #[test]
    fn address_filter_follows_rcr() {
        let station = [0x00, 0x0E, 0xC6, 0x01, 0x02, 0x03];
        let mut mac = receiving(station);
        assert_eq!(mac.receive(&frame(station, 60), true), Delivery::Accepted);
        assert_eq!(mac.receive(&frame([0xFF; 6], 60), true), Delivery::Accepted);
        let other = [0x02, 0, 0, 0, 0, 9];
        assert_eq!(mac.receive(&frame(other, 60), true), Delivery::Dropped);
        let multicast = [0x81; 6];
        assert_eq!(mac.receive(&frame(multicast, 60), true), Delivery::Dropped);
        // FB26 is bit 2 of MA3.
        write(&mut mac, MFA, &[0, 0, 0, 0x04, 0, 0, 0, 0]);
        write(&mut mac, RCR, &[RCR_SO | RCR_AB | RCR_AM]);
        assert_eq!(mac.receive(&frame(multicast, 60), true), Delivery::Accepted);
        write(&mut mac, RCR, &[RCR_SO | RCR_PRO]);
        assert_eq!(mac.receive(&frame(other, 60), true), Delivery::Accepted);
        let mut pause = frame([0x01, 0x80, 0xC2, 0, 0, 1], 60);
        pause[12..14].copy_from_slice(&PAUSE_TYPE);
        assert_eq!(mac.receive(&pause, true), Delivery::Dropped);
    }

    #[test]
    fn nothing_arrives_until_the_mac_is_started_and_linked() {
        let mut mac = Mac::new();
        assert_eq!(mac.receive(&frame([0xFF; 6], 60), true), Delivery::Dropped);
        let mut mac = receiving([0; 6]);
        assert_eq!(mac.receive(&frame([0xFF; 6], 60), false), Delivery::Dropped);
        write(&mut mac, PCR, &[PCR_RESET & !PCR_PSEL]);
        assert_eq!(mac.receive(&frame([0xFF; 6], 60), true), Delivery::Dropped);
    }

    #[test]
    fn a_full_buffer_pauses_the_partner_or_drops() {
        let mut mac = receiving([0; 6]);
        // 1514-byte frames take 6 pages each: five fit in 32.
        for _ in 0..5 {
            assert_eq!(
                mac.receive(&frame([0xFF; 6], 1514), true),
                Delivery::Accepted
            );
        }
        assert_eq!(mac.receive(&frame([0xFF; 6], 1514), true), Delivery::Paused);
        mac.pop_received_frame();
        assert_eq!(
            mac.receive(&frame([0xFF; 6], 1514), true),
            Delivery::Accepted
        );
        write(&mut mac, MSMR, &[MSMR_RE]);
        assert_eq!(
            mac.receive(&frame([0xFF; 6], 1514), true),
            Delivery::Dropped
        );
        write(&mut mac, RCR, &[0x40]);
        assert_eq!(mac.received_frame(), None, "stopping resets the buffer");
    }

    #[test]
    fn link_changes_are_sampled_every_200_ms() {
        let clock = SystemClock::Mhz100;
        let period = clock.hz() / 1000 * LINK_POLL_MS;
        let mut mac = Mac::new();
        write(&mut mac, PLCIE, &[PLCIE_PRIMARY]);
        mac.tick(period - 1, clock, true);
        assert!(!mac.interrupt_pending());
        assert_eq!(read(&mut mac, WPLS, 1), [0]);
        mac.tick(1, clock, true);
        assert!(mac.interrupt_pending());
        assert_eq!(read(&mut mac, WPLS, 1), [WPLS_PPLSCR | WPLS_PPLSR]);
        assert!(!mac.interrupt_pending(), "reading WPLS clears PPLSCR");
        assert_eq!(read(&mut mac, WPLS, 1), [WPLS_PPLSR]);
        write(&mut mac, PCR, &[PCR_PSEL]);
        assert!(!mac.phy_running());
        mac.tick(period, clock, true);
        assert_eq!(
            read(&mut mac, WPLS, 1),
            [WPLS_PPLSCR],
            "PHY reset drops the link"
        );
    }

    #[test]
    fn transmitted_frames_are_padded() {
        let mut mac = receiving([0x02, 0, 0, 0, 0, 1]);
        mac.transmit(vec![0xFF; 42], true).expect("started");
        mac.transmit(vec![0xFF; 42], false).expect("started");
        let sent = mac.take_transmitted();
        assert_eq!(sent.len(), 1, "no carrier, no frame");
        assert_eq!(sent[0].len(), MIN_FRAME);
    }

    #[test]
    fn a_stopped_mac_does_not_transmit() {
        let mut mac = Mac::new();
        assert!(
            mac.transmit(vec![0xFF; 60], true).is_err(),
            "RCR.SO resets to 0"
        );
        assert!(mac.take_transmitted().is_empty());
    }

    #[test]
    fn debug_buffer_access_and_unknown_registers_stop() {
        let mut mac = Mac::new();
        assert!(mac.write_command(0x01).is_err());
        mac.write_data(0x00);
        mac.write_data(RTSCR_GO);
        assert!(mac.write_command(RTSCR).is_err());
        for _ in 0..2 {
            mac.write_data(0);
        }
        assert!(mac.write_command(RCR).is_err(), "too many bytes");
    }
}

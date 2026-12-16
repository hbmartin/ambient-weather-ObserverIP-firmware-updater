//! The embedded 10/100M Ethernet PHY behind EPCR and EPDR (datasheet §4.16).
//!
//! Both SFRs are 16-bit registers reached through two byte accesses, low byte first.
//! Writing EPCR's high byte with GO set runs one MII management access. The access
//! completes immediately, so the first poll of GO already reads 0; the firmware polls
//! until it does, so the shorter latency changes timing only.
//!
//! The PHY's link partner is the simulator's virtual switch port, which is always
//! connected and advertises every 10/100 mode, so auto-negotiation resolves to
//! 100BASE-TX full duplex as soon as it is enabled or restarted.

use crate::board::Fault;

/// MII address of the embedded PHY: "fixed to 1_0000" (§4.16.1).
pub const EMBEDDED_PHY_ID: u8 = 0x10;

/// What an MII read returns when no PHY drives MDIO: the PHY's pull-up holds the
/// line at 1 when idle (§4.16.1, Figure 125).
const NO_PHY: u16 = 0xFFFF;

/// Writing this byte to EPCR aborts the command in progress (§4.16.2).
const ABORT: u8 = 0xFF;

const EPCR_REG_ADDR: u16 = 0x001F;
const EPCR_GO: u16 = 1 << 14;
const EPCR_READ: u16 = 1 << 15;

const BMCR: u8 = 0x00;
const BMSR: u8 = 0x01;
const PHYIDR1: u8 = 0x02;
const PHYIDR2: u8 = 0x03;
const ANAR: u8 = 0x04;
const ANLPAR: u8 = 0x05;
const ANER: u8 = 0x06;

const BMCR_RESET: u16 = 1 << 15;
const BMCR_SPEED_100: u16 = 1 << 13;
const BMCR_AN_ENABLE: u16 = 1 << 12;
const BMCR_POWER_DOWN: u16 = 1 << 11;
const BMCR_RESTART_AN: u16 = 1 << 9;
const BMCR_FULL_DUPLEX: u16 = 1 << 8;
/// Reset value from the BMCR table: speed 100, auto-negotiation on, full duplex.
const BMCR_DEFAULT: u16 = BMCR_SPEED_100 | BMCR_AN_ENABLE | BMCR_FULL_DUPLEX;
/// Writable BMCR bits; 6:0 are reserved read-only.
const BMCR_WRITABLE: u16 = 0xFF80;

/// BMSR capability bits that read 1 permanently: 100TX FD/HD, 10T FD/HD,
/// auto-negotiation ability, and extended capability.
const BMSR_CAPABILITIES: u16 = 0x7809;
const BMSR_AN_COMPLETE: u16 = 1 << 5;
const BMSR_LINK: u16 = 1 << 2;

/// PHYIDR1 reset value: OUI bits 3–18.
const PHYIDR1_VALUE: u16 = 0x003B;
/// PHYIDR2 reset value: OUI bits 19–24 `00_0110`, model `00_0101`, revision `0001`.
const PHYIDR2_VALUE: u16 = (0b00_0110 << 10) | (0b00_0101 << 4) | 0b0001;
/// ANAR reset value: 100TX FD/HD, 10T FD/HD, selector IEEE 802.3.
const ANAR_DEFAULT: u16 = 0x01E1;
/// Writable ANAR bits: RF, reserved 12:11, pause, the four abilities, and selector.
const ANAR_WRITABLE: u16 = 0x3DFF;
const ANAR_ABILITIES: u16 = 0x01E0;

/// What the virtual switch port advertises: ACK, 100TX FD/HD, 10T FD/HD, IEEE 802.3.
const PARTNER_ABILITY: u16 = 0x41E1;
/// ANER after negotiating with the virtual switch: link partner is AN-able.
const ANER_PARTNER_AN: u16 = 0x0001;

/// A 16-bit register reached as two byte accesses, low byte first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ByteWide {
    value: u16,
    read_high: bool,
    write_high: bool,
}

impl ByteWide {
    fn read(&mut self) -> u8 {
        let [low, high] = self.value.to_le_bytes();
        let byte = if self.read_high { high } else { low };
        self.read_high = !self.read_high;
        byte
    }

    /// Stores one byte; returns `true` once the high byte completes the word.
    fn write(&mut self, byte: u8) -> bool {
        let [low, high] = self.value.to_le_bytes();
        self.value = if self.write_high {
            u16::from_le_bytes([low, byte])
        } else {
            u16::from_le_bytes([byte, high])
        };
        self.write_high = !self.write_high;
        !self.write_high
    }

    fn restart(&mut self) {
        self.read_high = false;
        self.write_high = false;
    }
}

/// The station management interface and the embedded PHY's register file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phy {
    command: ByteWide,
    data: ByteWide,
    bmcr: u16,
    anar: u16,
    negotiated: bool,
    /// PCR.IPRL holds the PHY in reset.
    held: bool,
}

impl Default for Phy {
    fn default() -> Self {
        Self::new()
    }
}

impl Phy {
    /// A PHY in its reset state, cabled to the virtual switch.
    #[must_use]
    pub fn new() -> Self {
        let mut phy = Self {
            command: ByteWide::default(),
            data: ByteWide::default(),
            bmcr: BMCR_DEFAULT,
            anar: ANAR_DEFAULT,
            negotiated: false,
            held: false,
        };
        phy.negotiate();
        phy
    }

    /// Follows PCR.IPRL (p.211). While `held`, the PHY has no link and an MII
    /// access to it stops the run, because the datasheet does not say what one
    /// returns. Releasing it starts from the reset state and negotiates again.
    pub fn hold_in_reset(&mut self, held: bool) {
        if held || self.held {
            *self = Self {
                command: self.command,
                data: self.data,
                held,
                ..Self::new()
            };
        }
    }

    /// Reads the next byte of EPCR.
    pub fn read_command(&mut self) -> u8 {
        self.command.read()
    }

    /// Reads the next byte of EPDR.
    pub fn read_data(&mut self) -> u8 {
        self.data.read()
    }

    /// Writes the next byte of EPDR.
    pub fn write_data(&mut self, value: u8) {
        self.data.write(value);
    }

    /// Writes the next byte of EPCR, running the access once GO is written.
    ///
    /// # Errors
    ///
    /// Returns [`Fault::Unmodeled`] for an access to an embedded PHY register the
    /// datasheet marks reserved.
    pub fn write_command(&mut self, value: u8) -> Result<(), Fault> {
        if value == ABORT {
            self.command.restart();
            self.data.restart();
            self.command.value &= !EPCR_GO;
            return Ok(());
        }
        if !self.command.write(value) || self.command.value & EPCR_GO == 0 {
            return Ok(());
        }
        let command = self.command.value;
        let [_, high] = command.to_le_bytes();
        let phy_id = high & 0x1F;
        let register = u8::try_from(command & EPCR_REG_ADDR).expect("masked to 5 bits");
        if self.held && phy_id == EMBEDDED_PHY_ID {
            return Err(Fault::Unmodeled {
                what: "MII access while PCR.IPRL holds the embedded PHY in reset",
                address: u32::from(register),
            });
        }
        let result = if command & EPCR_READ == 0 {
            self.mii_write(phy_id, register, self.data.value)
        } else {
            self.mii_read(phy_id, register)
                .map(|value| self.data.value = value)
        };
        self.command.value &= !EPCR_GO;
        result
    }

    /// Whether the PHY reports a link to the virtual switch.
    #[must_use]
    pub fn link_up(&self) -> bool {
        !self.held
            && self.bmcr & BMCR_POWER_DOWN == 0
            && (self.negotiated || self.bmcr & BMCR_AN_ENABLE == 0)
    }

    fn negotiate(&mut self) {
        let powered = self.bmcr & BMCR_POWER_DOWN == 0;
        let common = self.anar & PARTNER_ABILITY & ANAR_ABILITIES;
        self.negotiated = powered && self.bmcr & BMCR_AN_ENABLE != 0 && common != 0;
    }

    fn mii_read(&mut self, phy_id: u8, register: u8) -> Result<u16, Fault> {
        if phy_id != EMBEDDED_PHY_ID {
            return Ok(NO_PHY);
        }
        Ok(match register {
            BMCR => self.bmcr,
            BMSR => {
                let mut value = BMSR_CAPABILITIES;
                if self.negotiated {
                    value |= BMSR_AN_COMPLETE;
                }
                if self.link_up() {
                    value |= BMSR_LINK;
                }
                value
            }
            PHYIDR1 => PHYIDR1_VALUE,
            PHYIDR2 => PHYIDR2_VALUE,
            ANAR => self.anar,
            ANLPAR if self.negotiated => PARTNER_ABILITY,
            ANER if self.negotiated => ANER_PARTNER_AN,
            ANLPAR | ANER => 0,
            _ => return Err(unmodeled(register)),
        })
    }

    fn mii_write(&mut self, phy_id: u8, register: u8, value: u16) -> Result<(), Fault> {
        if phy_id != EMBEDDED_PHY_ID {
            return Ok(());
        }
        match register {
            BMCR if value & BMCR_RESET != 0 => {
                self.bmcr = BMCR_DEFAULT;
                self.anar = ANAR_DEFAULT;
                self.negotiate();
            }
            BMCR => {
                self.bmcr = value & BMCR_WRITABLE & !BMCR_RESTART_AN;
                self.negotiate();
            }
            ANAR => self.anar = (self.anar & !ANAR_WRITABLE) | (value & ANAR_WRITABLE),
            BMSR | PHYIDR1 | PHYIDR2 | ANLPAR | ANER => {}
            _ => return Err(unmodeled(register)),
        }
        Ok(())
    }
}

fn unmodeled(register: u8) -> Fault {
    Fault::Unmodeled {
        what: "embedded PHY register",
        address: u32::from(register),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access(phy: &mut Phy, read: bool, phy_id: u8, register: u8) -> Result<(), Fault> {
        let high = phy_id | 0x40 | if read { 0x80 } else { 0 };
        phy.write_command(register)?;
        phy.write_command(high)
    }

    fn read(phy: &mut Phy, phy_id: u8, register: u8) -> u16 {
        access(phy, true, phy_id, register).expect("modeled register");
        let low = phy.read_data();
        u16::from_le_bytes([low, phy.read_data()])
    }

    fn write(phy: &mut Phy, register: u8, value: u16) {
        let [low, high] = value.to_le_bytes();
        phy.write_data(low);
        phy.write_data(high);
        access(phy, false, EMBEDDED_PHY_ID, register).expect("modeled register");
    }

    #[test]
    fn reads_identify_the_embedded_phy() {
        let mut phy = Phy::new();
        assert_eq!(read(&mut phy, EMBEDDED_PHY_ID, PHYIDR1), 0x003B);
        assert_eq!(read(&mut phy, EMBEDDED_PHY_ID, PHYIDR2), 0x1851);
        assert_eq!(read(&mut phy, EMBEDDED_PHY_ID, BMCR), 0x3100);
    }

    #[test]
    fn go_reads_clear_once_the_access_completes() {
        let mut phy = Phy::new();
        access(&mut phy, true, EMBEDDED_PHY_ID, BMSR).expect("modeled register");
        assert_eq!(phy.read_command(), BMSR);
        assert_eq!(phy.read_command() & 0x40, 0, "GO is clear");
    }

    #[test]
    fn absent_phys_read_as_the_mdio_pull_up() {
        let mut phy = Phy::new();
        assert_eq!(read(&mut phy, 0x01, BMSR), 0xFFFF);
    }

    #[test]
    fn auto_negotiation_with_the_virtual_switch_brings_the_link_up() {
        let mut phy = Phy::new();
        assert_eq!(read(&mut phy, EMBEDDED_PHY_ID, BMSR), 0x7809 | 0x20 | 0x04);
        assert_eq!(read(&mut phy, EMBEDDED_PHY_ID, ANLPAR), 0x41E1);
        write(&mut phy, BMCR, BMCR_POWER_DOWN | BMCR_AN_ENABLE);
        assert!(!phy.link_up());
        write(&mut phy, BMCR, BMCR_RESET);
        assert_eq!(read(&mut phy, EMBEDDED_PHY_ID, BMCR), 0x3100);
        assert!(phy.link_up());
    }

    #[test]
    fn powered_down_phy_loses_its_forced_link() {
        let mut phy = Phy::new();
        write(&mut phy, BMCR, 0);
        assert_ne!(read(&mut phy, EMBEDDED_PHY_ID, BMSR) & BMSR_LINK, 0);
        write(&mut phy, BMCR, BMCR_POWER_DOWN);
        assert_eq!(read(&mut phy, EMBEDDED_PHY_ID, BMSR) & BMSR_LINK, 0);
    }

    #[test]
    fn abort_restarts_both_byte_sequences() {
        let mut phy = Phy::new();
        phy.write_data(0x12);
        phy.write_command(BMCR).expect("first byte");
        phy.write_command(ABORT).expect("abort");
        assert_eq!(read(&mut phy, EMBEDDED_PHY_ID, PHYIDR1), 0x003B);
    }

    #[test]
    fn a_phy_held_in_reset_has_no_link_and_answers_no_access() {
        let mut phy = Phy::new();
        write(&mut phy, BMCR, BMCR_POWER_DOWN);
        phy.hold_in_reset(true);
        assert!(!phy.link_up());
        assert!(access(&mut phy, true, EMBEDDED_PHY_ID, BMSR).is_err());
        assert_eq!(read(&mut phy, 0x01, BMSR), 0xFFFF, "other PHYs as before");
        phy.hold_in_reset(true);
        assert!(!phy.link_up(), "still held");
        phy.hold_in_reset(false);
        assert!(phy.link_up(), "released: reset values, negotiated again");
        assert_eq!(read(&mut phy, EMBEDDED_PHY_ID, BMCR), BMCR_DEFAULT);
        phy.hold_in_reset(false);
        write(&mut phy, BMCR, BMCR_POWER_DOWN);
        phy.hold_in_reset(false);
        assert!(!phy.link_up(), "running PHYs keep their state");
    }

    #[test]
    fn reserved_registers_stop_the_simulation() {
        let mut phy = Phy::new();
        assert_eq!(
            access(&mut phy, true, EMBEDDED_PHY_ID, 0x07),
            Err(unmodeled(0x07))
        );
    }
}

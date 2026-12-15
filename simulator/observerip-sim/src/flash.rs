//! The on-chip flash and its command interface (datasheet §4.6.3–4.6.4).
//!
//! Software writes commands with `MOVX` while PCON.PWE is set (§4.4). Table 12 defines
//! them: two unlock cycles (`0xAA` at `0x555`, `0x55` at `0x2AA`, matched on address
//! bits A11–A0 only), then `0xA0` to program one byte, or `0x80` and a second unlock
//! to erase a sector (`0x30` at its address) or the chip (`0x10` at `0x555`). A wrong
//! address or value part-way through returns the flash to reading array data.
//!
//! Programming can only clear bits; only an erase sets them (§4.6.4, "Automatic
//! Program Commands"). Every operation completes at the write that starts it, so
//! software polling with Data# Polling or the toggle bits (Table 13) reads the final
//! array data at once. Hardware takes 9–300 µs per byte and 0.7–15 s per sector, but
//! the shim and the image both poll for completion, which a model without busy time
//! satisfies on the first read.
//!
//! Because an operation never stays in progress, the commands that only act on one
//! that is (Erase Suspend `0xB0`, Erase Resume `0x30`, and additional sector addresses
//! inside the sector-erase time-out window) cannot be honored. A write outside a
//! command sequence therefore stops the machine instead of being ignored.

use std::ops::Range;

use crate::board::Fault;
use crate::image::{ERASED, FLASH_SIZE};

/// Sector address ranges in flash (Table 11).
pub const SECTORS: [Range<u32>; 11] = [
    0x0_0000..0x0_4000,
    0x0_4000..0x0_6000,
    0x0_6000..0x0_8000,
    0x0_8000..0x1_0000,
    0x1_0000..0x2_0000,
    0x2_0000..0x3_0000,
    0x3_0000..0x4_0000,
    0x4_0000..0x5_0000,
    0x5_0000..0x6_0000,
    0x6_0000..0x7_0000,
    0x7_0000..0x8_0000,
];

/// Address bits A11–A0, the only ones that select a command cycle (Table 12, note 3).
const COMMAND_ADDRESS_MASK: u32 = 0x0FFF;
const UNLOCK_ADDRESS_1: u32 = 0x555;
const UNLOCK_ADDRESS_2: u32 = 0x2AA;
const UNLOCK_DATA_1: u8 = 0xAA;
const UNLOCK_DATA_2: u8 = 0x55;
const RESET: u8 = 0xF0;
const PROGRAM: u8 = 0xA0;
const ERASE_SETUP: u8 = 0x80;
const CHIP_ERASE: u8 = 0x10;
const SECTOR_ERASE: u8 = 0x30;

/// Where the flash is in a command sequence (Table 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    /// Reading array data.
    Read,
    /// First unlock cycle seen.
    Unlock1,
    /// Both unlock cycles seen.
    Unlock2,
    /// Program command seen; the next write is PA = PD.
    Program,
    /// Erase set-up seen.
    EraseSetup,
    /// First unlock cycle after the erase set-up seen.
    EraseUnlock1,
    /// Second unlock cycle after the erase set-up seen.
    EraseUnlock2,
}

/// The 512 KB on-chip flash array and its command state machine.
#[derive(Debug, Clone)]
pub struct Flash {
    array: Box<[u8]>,
    command: Command,
    modified: bool,
}

impl Flash {
    /// Wraps `array` as the flash contents, reading array data.
    ///
    /// # Panics
    ///
    /// Panics if `array` is not exactly [`FLASH_SIZE`] bytes.
    #[must_use]
    pub fn new(array: Box<[u8]>) -> Self {
        assert_eq!(array.len(), FLASH_SIZE, "flash must be {FLASH_SIZE} bytes");
        Self {
            array,
            command: Command::Read,
            modified: false,
        }
    }

    /// The array contents.
    #[must_use]
    pub fn contents(&self) -> &[u8] {
        &self.array
    }

    /// Reads the byte at a flash address; `None` past the end of the array.
    #[must_use]
    pub fn read(&self, address: u32) -> Option<u8> {
        self.array.get(usize::try_from(address).ok()?).copied()
    }

    /// Reports whether a program or erase changed the array since the last call.
    pub fn take_modified(&mut self) -> bool {
        std::mem::take(&mut self.modified)
    }

    /// Handles a program-memory write at a flash address.
    ///
    /// # Errors
    ///
    /// Returns [`Fault::Unmodeled`] for a write outside a command sequence (see the
    /// module documentation) and [`Fault::ProgramWrite`] for one past the array.
    pub fn write(&mut self, address: u32, value: u8) -> Result<(), Fault> {
        let index = usize::try_from(address)
            .ok()
            .filter(|&index| index < self.array.len())
            .ok_or(Fault::ProgramWrite { address, value })?;
        let cycle = (address & COMMAND_ADDRESS_MASK, value);
        self.command = match (self.command, cycle) {
            // After the program command, any value is data, even the reset command.
            (Command::Program, _) => {
                self.array[index] &= value;
                self.modified = true;
                Command::Read
            }
            (_, (_, RESET)) => Command::Read,
            (Command::Read, (UNLOCK_ADDRESS_1, UNLOCK_DATA_1)) => Command::Unlock1,
            (Command::Read, _) => {
                return Err(Fault::Unmodeled {
                    what: "flash write outside a command sequence",
                    address,
                });
            }
            (Command::Unlock1, (UNLOCK_ADDRESS_2, UNLOCK_DATA_2)) => Command::Unlock2,
            (Command::Unlock2, (UNLOCK_ADDRESS_1, PROGRAM)) => Command::Program,
            (Command::Unlock2, (UNLOCK_ADDRESS_1, ERASE_SETUP)) => Command::EraseSetup,
            (Command::EraseSetup, (UNLOCK_ADDRESS_1, UNLOCK_DATA_1)) => Command::EraseUnlock1,
            (Command::EraseUnlock1, (UNLOCK_ADDRESS_2, UNLOCK_DATA_2)) => Command::EraseUnlock2,
            (Command::EraseUnlock2, (UNLOCK_ADDRESS_1, CHIP_ERASE)) => {
                self.array.fill(ERASED);
                self.modified = true;
                Command::Read
            }
            (Command::EraseUnlock2, (_, SECTOR_ERASE)) => {
                let sector = sector_of(address);
                let start = usize::try_from(sector.start).expect("sector fits in usize");
                let end = usize::try_from(sector.end).expect("sector fits in usize");
                self.array[start..end].fill(ERASED);
                self.modified = true;
                Command::Read
            }
            // A wrong cycle part-way through a sequence returns to reading array data.
            _ => Command::Read,
        };
        Ok(())
    }
}

/// The sector holding a flash address that is inside the array.
fn sector_of(address: u32) -> Range<u32> {
    SECTORS
        .into_iter()
        .find(|sector| sector.contains(&address))
        .expect("every address inside the array lies in a sector")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flash() -> Flash {
        let mut array = vec![ERASED; FLASH_SIZE].into_boxed_slice();
        array[0x3FFF] = 0x00;
        array[0x4000] = 0x12;
        array[0x5FFF] = 0x34;
        array[0x6000] = 0x56;
        Flash::new(array)
    }

    fn unlock(flash: &mut Flash, base: u32) {
        flash.write(base + 0x555, 0xAA).expect("unlock 1");
        flash.write(base + 0x2AA, 0x55).expect("unlock 2");
    }

    #[test]
    fn sectors_tile_the_array() {
        let mut next = 0;
        for sector in SECTORS {
            assert_eq!(sector.start, next);
            next = sector.end;
        }
        assert_eq!(usize::try_from(next).expect("small"), FLASH_SIZE);
    }

    #[test]
    fn byte_program_clears_bits_only() {
        let mut flash = flash();
        unlock(&mut flash, 0x4000);
        flash.write(0x4555, PROGRAM).expect("program command");
        flash.write(0x7_0001, 0xA5).expect("program data");
        assert_eq!(flash.read(0x7_0001), Some(0xA5));
        assert!(flash.take_modified());
        assert!(!flash.take_modified());

        unlock(&mut flash, 0x0000);
        flash.write(0x0555, PROGRAM).expect("program command");
        flash.write(0x7_0001, 0x5A).expect("program data");
        assert_eq!(flash.read(0x7_0001), Some(0x00), "0 bits stay 0");

        unlock(&mut flash, 0x4000);
        flash.write(0x4555, PROGRAM).expect("program command");
        flash
            .write(0x7_0002, RESET)
            .expect("data equal to the reset command");
        assert_eq!(flash.read(0x7_0002), Some(RESET));
    }

    #[test]
    fn sector_erase_erases_exactly_one_sector() {
        let mut flash = flash();
        unlock(&mut flash, 0x4000);
        flash.write(0x4555, ERASE_SETUP).expect("erase set-up");
        unlock(&mut flash, 0x4000);
        flash.write(0x5123, SECTOR_ERASE).expect("sector address");
        assert_eq!(flash.read(0x4000), Some(ERASED));
        assert_eq!(flash.read(0x5FFF), Some(ERASED));
        assert_eq!(flash.read(0x3FFF), Some(0x00), "SA0 untouched");
        assert_eq!(flash.read(0x6000), Some(0x56), "SA2 untouched");
    }

    #[test]
    fn wrong_cycle_returns_to_read_mode() {
        let mut flash = flash();
        flash.write(0x4555, 0xAA).expect("unlock 1");
        flash.write(0x4555, 0x55).expect("wrong address resets");
        assert_eq!(
            flash.write(0x4000, 0x00),
            Err(Fault::Unmodeled {
                what: "flash write outside a command sequence",
                address: 0x4000
            })
        );
        assert_eq!(flash.read(0x4000), Some(0x12));
    }

    #[test]
    fn reset_command_aborts_a_sequence() {
        let mut flash = flash();
        unlock(&mut flash, 0x4000);
        flash.write(0x4000, RESET).expect("reset");
        flash.write(0x4000, RESET).expect("reset while reading");
        assert!(flash.write(0x4001, 0x00).is_err(), "back in read mode");
        assert!(!flash.take_modified());
    }

    #[test]
    fn writes_past_the_array_fault() {
        let mut flash = flash();
        assert_eq!(
            flash.write(0x8_0000, 0xAA),
            Err(Fault::ProgramWrite {
                address: 0x8_0000,
                value: 0xAA
            })
        );
    }
}

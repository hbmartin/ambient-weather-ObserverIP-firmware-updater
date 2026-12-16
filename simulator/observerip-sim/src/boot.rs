//! The boot region: flash below the image's load address, which the vendor image
//! does not contain.
//!
//! On hardware this region holds ASIX's boot loader. The simulator either loads a
//! real one from a file ([`BootRegion::Image`]) or builds a [`synthetic`] shim that
//! does only what the 4.6.2 image needs from its loader:
//!
//! - **Reset.** The core starts at `0x000000` in LARGE mode (§4.4), but the image's
//!   reset jump at [`ENTRY_ADDRESS`] is a FLAT-mode `LJMP`. The shim clears
//!   CSREPR.FARM, switches to FLAT mode with the timed-access sequence the image
//!   itself uses at `0x009A52`, then jumps there. The simulator keeps FARM across a
//!   watchdog reset, following the reset split in Figure 50. With FARM set, the
//!   jump would land in the boot sector.
//! - **Watchdog reset.** A watchdog reset leaves WDCON.EWT set and CKCON at its
//!   2^17-clock interval (§4.9.3). The image arms the watchdog only at `0x02DA7C`,
//!   after the WTRF check at `0x03FFA0` that turns a watchdog reset into a software
//!   reboot, and it takes about 2.3 million clocks to reach that check. So when
//!   WDCON.WTRF is set, the shim clears EWT under timed access before entering the
//!   image, and leaves WTRF for the image to find. The vendor loader's own handling
//!   is unknown; this is the least the image needs.
//! - **Interrupt vectors.** Hardware vectors to `0x03 + 8·i` (Table 18). The image
//!   relocates its vector table to `VECTOR_BASE + v`, so each vector the image
//!   implements jumps to its relocated slot. `docs/ObserverIP-Simulator.md` records
//!   the handler evidence for each one.
//! - **INT2 (DMA).** The datasheet requires the INT2 service routine to live in
//!   program SRAM (§4.6.2), and the image's slot for it holds no jump, so the shim
//!   grants the bus as §4.6.2 prescribes: set DBAR.BUS_GR, then wait for BUS_REQ to
//!   clear.
//! - **Every other vector** holds the undefined opcode `0xA5`, so taking it stops the
//!   machine with [`StepError::UnhandledInterrupt`](crate::machine::StepError).
//! - **Configuration store** at [`CONFIG_STORE`]. The image keeps its configuration
//!   block at [`CONFIG_SECTOR`], flash sector SA1 (Table 11): it reads the block there
//!   with `MOVC`, and when the block is invalid it builds defaults in xDATA and calls
//!   `0x003F00` through a far code pointer (`0x044977`) with a Keil generic pointer
//!   to the block in R3:R2:R1 and its length in R4:R5, reporting "Failed to program
//!   Configration Data!!" when R7 comes back 0. The image never sets PCON.PWE
//!   itself, so this loader entry is what writes flash. The shim's version erases
//!   SA1 and programs the block at its start with the §4.6.4 command sequences,
//!   returning 1 in R7 once every byte reads back.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use crate::cpu::Interrupt;
use crate::image::{ENTRY_ADDRESS, ERASED, LOAD_ADDRESS, VECTOR_BASE};

/// The opcode the 80390 leaves undefined, used to trap unexpected vectors.
pub const TRAP_OPCODE: u8 = 0xA5;

/// Vectors the 4.6.2 image implements with a jump in its relocated table.
pub const RELOCATED_VECTORS: [Interrupt; 7] = [
    Interrupt::Int0,
    Interrupt::Int1,
    Interrupt::Uart0,
    Interrupt::Int4,
    Interrupt::Int5,
    Interrupt::Int6,
    Interrupt::Watchdog,
];

/// The loader entry that stores the image's configuration block in flash.
pub const CONFIG_STORE: u32 = 0x3F00;

/// Flash sector SA1, where the image reads its configuration block.
pub const CONFIG_SECTOR: std::ops::Range<u32> = 0x4000..0x6000;

/// Where the shim's reset code starts, after the last vector slot.
const RESET_CODE: u32 = 0x0070;
/// Where the shim's INT2 service routine starts.
const INT2_ROUTINE: u32 = 0x0080;
/// Where the shim's watchdog-reset handling starts, which the reset code enters.
const WATCHDOG_ROUTINE: u32 = 0x0090;

const TA: u8 = 0xEB;
const ACON: u8 = 0x9D;
const ACON_FLAT: u8 = 0x02;
const DBAR: u8 = 0x9A;
const DBAR_BUS_GR: u8 = 0x80;
const ACC: u8 = 0xE0;
/// Bit addresses of WDCON.1 (EWT) and WDCON.2 (WTRF).
const WDCON_EWT: u8 = 0xD9;
const WDCON_WTRF: u8 = 0xDA;
/// Bit address of ACC.0, which holds DBAR.BUS_REQ after `MOV A,DBAR`.
const ACC_0: u8 = 0xE0;
/// Bit addresses of ACC.5 and ACC.7, which hold Q5 and Q7 of a flash status read.
const ACC_5: u8 = 0xE5;
const ACC_7: u8 = 0xE7;
const B: u8 = 0xF0;
const DPL0: u8 = 0x82;
const DPH0: u8 = 0x83;
const DPL1: u8 = 0x84;
const DPH1: u8 = 0x85;
const DPS: u8 = 0x86;
const PCON: u8 = 0x87;
const PCON_PWE: u8 = 0x10;
const CSREPR: u8 = 0x8F;
const CSREPR_FARM: u8 = 0x04;
const DPX0: u8 = 0x93;
const DPX1: u8 = 0x95;
const IE: u8 = 0xA8;
/// Bit address of IE.7, EA.
const EA: u8 = 0xAF;
/// Keil generic-pointer type byte for xDATA bank 0, as the image's pointer helpers
/// decode it (`0x00677D`: type − 1 is DPX).
const XDATA_POINTER: u8 = 0x01;
/// Command addresses on A11–A0 (Table 12), reached through the FARM window.
const UNLOCK_1: u32 = 0x4000 + 0x555;
const UNLOCK_2: u32 = 0x4000 + 0x2AA;

/// What occupies flash below [`LOAD_ADDRESS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootRegion {
    /// The simulator's [`synthetic`] shim.
    Synthetic,
    /// Bytes from a real boot loader, starting at address 0.
    Image(Vec<u8>),
}

impl BootRegion {
    /// Reads a boot loader image from `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or does not fit below the
    /// application's load address.
    pub fn load(path: &Path) -> Result<Self, LoadBootError> {
        let bytes = fs::read(path).map_err(LoadBootError::Io)?;
        let limit = usize::try_from(LOAD_ADDRESS).expect("load address fits in usize");
        if bytes.len() > limit {
            return Err(LoadBootError::TooLarge { len: bytes.len() });
        }
        Ok(Self::Image(bytes))
    }

    /// The bytes to place at flash address 0.
    #[must_use]
    pub fn bytes(&self) -> Vec<u8> {
        match self {
            Self::Synthetic => synthetic(),
            Self::Image(bytes) => bytes.clone(),
        }
    }
}

/// Why a boot loader image could not be used.
#[derive(Debug)]
#[non_exhaustive]
pub enum LoadBootError {
    /// The file could not be read.
    Io(io::Error),
    /// The file is larger than the region below the application.
    TooLarge {
        /// File length in bytes.
        len: usize,
    },
}

impl fmt::Display for LoadBootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(_) => f.write_str("cannot read the boot loader image"),
            Self::TooLarge { len } => write!(
                f,
                "boot loader image of {len} bytes does not fit below {LOAD_ADDRESS:#x}"
            ),
        }
    }
}

impl Error for LoadBootError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::TooLarge { .. } => None,
        }
    }
}

/// Machine code placed at fixed addresses.
struct Assembler {
    bytes: Vec<u8>,
}

impl Assembler {
    fn at(&mut self, address: u32, code: &[u8]) {
        let start = usize::try_from(address).expect("shim addresses are small");
        let end = start + code.len();
        if self.bytes.len() < end {
            self.bytes.resize(end, ERASED);
        }
        self.bytes[start..end].copy_from_slice(code);
    }
}

/// Code assembled at a fixed origin, with labels for branch and call targets.
struct Routine {
    origin: u32,
    code: Vec<u8>,
    labels: BTreeMap<&'static str, u32>,
    fixups: Vec<Fixup>,
}

/// A target address to fill in once every label is known.
enum Fixup {
    /// An 8-bit offset at `at`, relative to the address `next` after the instruction.
    Relative {
        at: usize,
        next: u32,
        target: &'static str,
    },
    /// A FLAT-mode 24-bit address at `at`.
    Absolute { at: usize, target: &'static str },
}

impl Routine {
    fn new(origin: u32) -> Self {
        Self {
            origin,
            code: Vec::new(),
            labels: BTreeMap::new(),
            fixups: Vec::new(),
        }
    }

    fn here(&self) -> u32 {
        self.origin + u32::try_from(self.code.len()).expect("routines are small")
    }

    fn emit(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    fn label(&mut self, name: &'static str) {
        let previous = self.labels.insert(name, self.here());
        assert!(previous.is_none(), "label {name} defined twice");
    }

    /// Emits `prefix`, then the relative offset to `target`, which 8051 relative
    /// branches always place last.
    fn branch(&mut self, prefix: &[u8], target: &'static str) {
        self.emit(prefix);
        let at = self.code.len();
        self.emit(&[0]);
        let next = self.here();
        self.fixups.push(Fixup::Relative { at, next, target });
    }

    /// Emits a FLAT-mode `LCALL` to `target`.
    fn lcall(&mut self, target: &'static str) {
        self.emit(&[0x12]);
        let at = self.code.len();
        self.emit(&[0, 0, 0]);
        self.fixups.push(Fixup::Absolute { at, target });
    }

    fn finish(mut self) -> Vec<u8> {
        for fixup in std::mem::take(&mut self.fixups) {
            match fixup {
                Fixup::Relative { at, next, target } => {
                    let offset = i64::from(self.address(target)) - i64::from(next);
                    let offset = i8::try_from(offset)
                        .unwrap_or_else(|_| panic!("{target} is {offset} bytes away"));
                    self.code[at] = offset.to_be_bytes()[0];
                }
                Fixup::Absolute { at, target } => {
                    let [_, ext, high, low] = self.address(target).to_be_bytes();
                    self.code[at..at + 3].copy_from_slice(&[ext, high, low]);
                }
            }
        }
        self.code
    }

    fn address(&self, label: &'static str) -> u32 {
        *self
            .labels
            .get(label)
            .unwrap_or_else(|| panic!("label {label} is not defined"))
    }
}

/// FLAT-mode `MOV DPTR,#data24`.
fn mov_dptr(value: u32) -> [u8; 4] {
    let [_, ext, high, low] = value.to_be_bytes();
    [0x90, ext, high, low]
}

/// The configuration store described in the module documentation, in FLAT mode.
///
/// In: R3:R2:R1 is a generic pointer to the block, R4:R5 its length. Out: R7 is 1
/// when the block is in flash at the start of [`CONFIG_SECTOR`], else 0. It clobbers
/// A, B, DPTR0, R0–R7 and the flags, as a Keil function may; it restores IE, DPS and
/// DPTR1. Interrupts stay off throughout, because FARM remaps the image's vector
/// slots while it is set.
fn config_store() -> Vec<u8> {
    let [_, _, sector_high, sector_low] = CONFIG_SECTOR.start.to_be_bytes();
    let sector_len = CONFIG_SECTOR.end - CONFIG_SECTOR.start;
    let [_, _, max_high, max_low] = (sector_len + 1).to_be_bytes();
    let mut r = Routine::new(CONFIG_STORE);
    r.emit(&[0x7F, 0x00]); // MOV R7,#0  (failed until stored)
    r.branch(&[0xBB, XDATA_POINTER], "reject"); // CJNE R3,#1,reject  (xDATA bank 0 only)
    r.emit(&[0xEC, 0x4D]); // MOV A,R4 ; ORL A,R5
    r.branch(&[0x60], "reject"); // JZ reject  (empty block)
    r.emit(&[0xC3, 0xED, 0x94, max_low, 0xEC, 0x94, max_high]); // CLR C ; len − (sector + 1)
    r.branch(&[0x40], "start"); // JC start  (fits in the sector)
    r.label("reject");
    r.emit(&[0x22]); // RET
    r.label("start");
    r.emit(&[0xC0, IE, 0xC2, EA]); // PUSH IE ; CLR EA
    r.emit(&[0xC0, DPS, 0xC0, DPL1, 0xC0, DPH1, 0xC0, DPX1]); // save DPS and DPTR1
    r.emit(&[0x89, DPL0, 0x8A, DPH0, 0x75, DPX0, 0x00]); // DPTR0 = source
    r.emit(&[0x75, DPS, 0x01]); // MOV DPS,#1  (DPTR means DPTR1 from here)
    r.emit(&[0x43, PCON, PCON_PWE]); // ORL PCON,#PWE
    // Sector erase (Table 12): five command cycles, then 0x30 at the sector.
    r.emit(&[0x7A, 0x80]); // MOV R2,#0x80
    r.lcall("command");
    r.lcall("unlock");
    r.emit(&[0x53, CSREPR, !CSREPR_FARM]); // ANL CSREPR,#~FARM
    r.emit(&mov_dptr(CONFIG_SECTOR.start));
    r.emit(&[0x74, 0x30, 0xF0]); // MOV A,#0x30 ; MOVX @DPTR,A
    r.emit(&[0x75, B, 0xFF]); // MOV B,#0xFF  (erased)
    r.lcall("poll");
    r.branch(&[0x40], "finish"); // JC finish
    r.emit(&[0x7E, sector_high, 0x78, sector_low]); // R6:R0 = destination
    r.label("next");
    r.emit(&[0x75, DPS, 0x00, 0xE0, 0xA3, 0xF5, B]); // B = next source byte
    r.emit(&[0x75, DPS, 0x01]);
    r.emit(&[0x7A, 0xA0]); // MOV R2,#0xA0  (byte program)
    r.lcall("command");
    r.emit(&[0x88, DPL1, 0x8E, DPH1]); // DPTR1 = destination (DPX1 is 0)
    r.emit(&[0xE5, B, 0xF0]); // MOV A,B ; MOVX @DPTR,A
    r.lcall("poll");
    r.branch(&[0x40], "finish"); // JC finish
    r.emit(&[0x08]); // INC R0
    r.branch(&[0xB8, 0x00], "count"); // CJNE R0,#0,count
    r.emit(&[0x0E]); // INC R6
    r.label("count");
    r.emit(&[0xED]); // MOV A,R5
    r.branch(&[0x70], "low"); // JNZ low
    r.emit(&[0x1C]); // DEC R4
    r.label("low");
    r.emit(&[0x1D, 0xED, 0x4C]); // DEC R5 ; MOV A,R5 ; ORL A,R4
    r.branch(&[0x70], "next"); // JNZ next
    r.emit(&[0x7F, 0x01]); // MOV R7,#1
    r.label("finish");
    r.emit(&[0x53, CSREPR, !CSREPR_FARM]); // ANL CSREPR,#~FARM
    r.emit(&[0x53, PCON, !PCON_PWE]); // ANL PCON,#~PWE
    r.emit(&[0xD0, DPX1, 0xD0, DPH1, 0xD0, DPL1, 0xD0, DPS, 0xD0, IE]);
    r.emit(&[0x22]); // RET

    // Two unlock cycles, with FARM set as §4.6.4 case 3 does; leaves FARM set.
    r.label("unlock");
    r.emit(&[0x43, CSREPR, CSREPR_FARM]); // ORL CSREPR,#FARM
    r.emit(&mov_dptr(UNLOCK_1));
    r.emit(&[0x74, 0xAA, 0xF0]); // MOV A,#0xAA ; MOVX @DPTR,A
    r.emit(&mov_dptr(UNLOCK_2));
    r.emit(&[0x74, 0x55, 0xF0]); // MOV A,#0x55 ; MOVX @DPTR,A
    r.emit(&[0x22]);

    // Unlock cycles and the command byte in R2, then FARM cleared again.
    r.label("command");
    r.lcall("unlock");
    r.emit(&mov_dptr(UNLOCK_1));
    r.emit(&[0xEA, 0xF0]); // MOV A,R2 ; MOVX @DPTR,A
    r.emit(&[0x53, CSREPR, !CSREPR_FARM]); // ANL CSREPR,#~FARM
    r.emit(&[0x22]);

    // Data# Polling (Figure 59) at DPTR for the byte in B; C set on failure.
    r.label("poll");
    r.emit(&[0xE4, 0x93, 0xF9, 0x65, B]); // CLR A ; MOVC A,@A+DPTR ; MOV R1,A ; XRL A,B
    r.branch(&[0x30, ACC_7], "verify"); // JNB ACC.7,verify  (Q7 is true data)
    r.emit(&[0xE9]); // MOV A,R1
    r.branch(&[0x30, ACC_5], "poll"); // JNB ACC.5,poll  (within time limits)
    r.emit(&[0xE4, 0x93, 0x65, B]); // read again: Q7 may change with Q5
    r.branch(&[0x30, ACC_7], "verify");
    r.emit(&[0xD3, 0x22]); // SETB C ; RET
    r.label("verify");
    r.emit(&[0xE4, 0x93]); // CLR A ; MOVC A,@A+DPTR
    r.branch(&[0xB5, B], "failed"); // CJNE A,B,failed  (a 0 bit cannot be programmed to 1)
    r.emit(&[0xC3, 0x22]); // CLR C ; RET
    r.label("failed");
    r.emit(&[0xD3, 0x22]); // SETB C ; RET
    r.finish()
}

/// FLAT-mode `LJMP`: opcode and a 24-bit big-endian target.
fn ljmp_flat(target: u32) -> [u8; 4] {
    let [_, ext, high, low] = target.to_be_bytes();
    [0x02, ext, high, low]
}

/// LARGE-mode `LJMP`: opcode and a 16-bit big-endian target.
fn ljmp_large(target: u32) -> [u8; 3] {
    let [_, _, high, low] = target.to_be_bytes();
    [0x02, high, low]
}

/// Builds the synthetic boot shim described in the module documentation.
#[must_use]
pub fn synthetic() -> Vec<u8> {
    let mut asm = Assembler { bytes: Vec::new() };
    // Reset runs in LARGE mode.
    asm.at(0x0000, &ljmp_large(RESET_CODE));
    for source in Interrupt::ALL {
        let vector = u32::from(source.vector());
        if RELOCATED_VECTORS.contains(&source) {
            asm.at(vector, &ljmp_flat(VECTOR_BASE + vector));
        } else if source == Interrupt::Int2 {
            asm.at(vector, &ljmp_flat(INT2_ROUTINE));
        } else {
            asm.at(vector, &[TRAP_OPCODE]);
        }
    }
    let no_farm = !CSREPR_FARM;
    let mut reset = vec![
        0x53, CSREPR, no_farm, // ANL CSREPR,#~FARM
        0x75, TA, 0xAA, // MOV TA,#0xAA
        0x75, TA, 0x55, // MOV TA,#0x55
        0x75, ACON, ACON_FLAT, // MOV ACON,#0x02  (FLAT mode)
    ];
    reset.extend_from_slice(&ljmp_flat(WATCHDOG_ROUTINE));
    assert!(
        RESET_CODE + u32::try_from(reset.len()).expect("small") <= INT2_ROUTINE,
        "the reset code must end before the INT2 routine"
    );
    asm.at(RESET_CODE, &reset);
    let mut watchdog = Routine::new(WATCHDOG_ROUTINE);
    watchdog.branch(&[0x30, WDCON_WTRF], "enter"); // JNB WTRF,enter
    watchdog.emit(&[0x75, TA, 0xAA, 0x75, TA, 0x55]); // timed access
    watchdog.emit(&[0xC2, WDCON_EWT]); // CLR EWT
    watchdog.label("enter");
    watchdog.emit(&ljmp_flat(ENTRY_ADDRESS));
    asm.at(WATCHDOG_ROUTINE, &watchdog.finish());
    let int2 = [
        0xC0,
        ACC, // PUSH ACC
        0x43,
        DBAR,
        DBAR_BUS_GR, // ORL DBAR,#0x80  (grant the bus)
        0xE5,
        DBAR, // MOV A,DBAR
        0x20,
        ACC_0,
        0xFB, // JB ACC.0,-5  (until BUS_REQ clears)
        0xD0,
        ACC,  // POP ACC
        0x32, // RETI
    ];
    assert!(
        INT2_ROUTINE + u32::try_from(int2.len()).expect("small") <= WATCHDOG_ROUTINE,
        "the INT2 routine must end before the watchdog routine"
    );
    asm.at(INT2_ROUTINE, &int2);
    let store = config_store();
    assert!(
        CONFIG_STORE + u32::try_from(store.len()).expect("small") < 0x3FFF,
        "the configuration store must stay below the read-protection byte (Table 14)"
    );
    asm.at(CONFIG_STORE, &store);
    asm.bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{Board, Reset, SystemClock};
    use crate::cpu::{AddressMode, Bus, SfrRead};
    use crate::disasm;
    use crate::machine::Machine;

    fn listing(bytes: &[u8], mode: AddressMode, start: u32, count: usize) -> Vec<String> {
        let mut pc = start;
        (0..count)
            .map(|_| {
                let instruction = disasm::decode(mode, pc, |address| {
                    bytes[usize::try_from(address).expect("small")]
                });
                pc += u32::try_from(instruction.bytes.len()).expect("short");
                instruction.text
            })
            .collect()
    }

    #[test]
    fn reset_switches_to_flat_mode_and_enters_the_image() {
        let shim = synthetic();
        assert_eq!(listing(&shim, AddressMode::Large, 0, 1), ["LJMP 0x000070"]);
        assert_eq!(
            listing(&shim, AddressMode::Large, RESET_CODE, 4),
            [
                "ANL CSREPR,#0xfb",
                "MOV TA,#0xaa",
                "MOV TA,#0x55",
                "MOV ACON,#0x02"
            ]
        );
        assert_eq!(
            listing(&shim, AddressMode::Flat, RESET_CODE + 12, 1),
            ["LJMP 0x000090"]
        );
        assert_eq!(
            listing(&shim, AddressMode::Flat, WATCHDOG_ROUTINE, 5),
            [
                "JNB WDCON.2,0x00009b",
                "MOV TA,#0xaa",
                "MOV TA,#0x55",
                "CLR WDCON.1",
                "LJMP 0x00601f"
            ]
        );
    }

    #[test]
    fn vectors_jump_to_relocated_slots_or_trap() {
        let shim = synthetic();
        assert_eq!(
            listing(&shim, AddressMode::Flat, 0x23, 1),
            ["LJMP 0x006043"]
        );
        assert_eq!(
            listing(&shim, AddressMode::Flat, 0x63, 1),
            ["LJMP 0x006083"]
        );
        assert_eq!(
            listing(&shim, AddressMode::Flat, 0x3B, 1),
            ["LJMP 0x000080"]
        );
        assert_eq!(shim[0x0B], TRAP_OPCODE, "Timer 0 traps");
        assert_eq!(shim[0x43], TRAP_OPCODE, "INT3 traps");
    }

    /// Runs the configuration store from a FLAT caller at the image's load address
    /// and returns the machine stopped after the call, with R7 holding the result.
    fn store(pointer_type: u8, block: &[u8], length: u16, old_config: u8) -> Machine {
        let mut flash = vec![ERASED; crate::image::FLASH_SIZE].into_boxed_slice();
        let shim = synthetic();
        flash[..shim.len()].copy_from_slice(&shim);
        flash[0x4000..0x6000].fill(old_config);
        let [length_high, length_low] = length.to_be_bytes();
        let caller = [
            0x75,
            0x81,
            0x60, // MOV SP,#0x60
            0xD2,
            EA, // SETB EA
            0x7B,
            pointer_type, // MOV R3,#type
            0x7A,
            0x10,
            0x79,
            0x00, // R2:R1 = 0x1000
            0x7C,
            length_high,
            0x7D,
            length_low, // R4:R5 = length
            0x12,
            0x00,
            0x3F,
            0x00, // LCALL 0x003F00
            0x80,
            0xFE, // SJMP $
        ];
        let start = usize::try_from(LOAD_ADDRESS).expect("small");
        flash[start..start + caller.len()].copy_from_slice(&caller);
        let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));
        machine.board_mut().xram_mut()[0x1000..0x1000 + block.len()].copy_from_slice(block);
        machine.cpu_mut().set_mode(AddressMode::Flat);
        machine.cpu_mut().set_pc(LOAD_ADDRESS);
        let end = LOAD_ADDRESS + u32::try_from(caller.len()).expect("small") - 2;
        let reached = machine.run_to(end, 1_000_000).expect("the store runs");
        assert!(reached, "the store returns");
        machine
    }

    fn result(machine: &Machine) -> u8 {
        machine.cpu().registers().r[7]
    }

    #[test]
    fn config_store_erases_sa1_and_programs_the_block() {
        let block: Vec<u8> = (0..=0xFF).chain(0..0x4C).collect();
        let length = u16::try_from(block.len()).expect("0x14C bytes");
        let machine = store(XDATA_POINTER, &block, length, 0x00);
        assert_eq!(result(&machine), 1);
        let flash = machine.board().flash();
        assert_eq!(&flash[0x4000..0x4000 + block.len()], &block[..]);
        assert!(
            flash[0x4000 + block.len()..0x6000]
                .iter()
                .all(|&b| b == ERASED)
        );
        assert_eq!(flash[0x6000], 0x75, "the image's sector is untouched");
        assert_eq!(
            machine.board().peek_code(0x4000),
            Some(block[0]),
            "FARM cleared"
        );
        let cpu = machine.cpu();
        assert_eq!(cpu.ie() & 0x80, 0x80, "EA restored");
        assert_eq!(cpu.pcon() & PCON_PWE, 0, "PWE cleared");
        let registers = cpu.registers();
        assert_eq!(registers.dps, 0, "DPS restored");
        assert_eq!(registers.sp, 0x60, "stack balanced");
    }

    #[test]
    fn config_store_rejects_other_pointers_and_oversized_blocks() {
        for (pointer_type, length) in [
            (0x00, 4),
            (0x81, 4),
            (XDATA_POINTER, 0),
            (XDATA_POINTER, 0x2001),
        ] {
            let machine = store(pointer_type, &[1, 2, 3, 4], length, 0x00);
            assert_eq!(
                result(&machine),
                0,
                "type {pointer_type:#x}, length {length:#x}"
            );
            assert_eq!(machine.board().flash()[0x4000], 0x00, "flash untouched");
        }
    }

    #[test]
    fn config_store_accepts_a_full_sector() {
        let block = vec![0x5A; 0x2000];
        let machine = store(XDATA_POINTER, &block, 0x2000, 0xFF);
        assert_eq!(result(&machine), 1);
        assert!(
            machine.board().flash()[0x4000..0x6000]
                .iter()
                .all(|&b| b == 0x5A)
        );
    }

    #[test]
    fn watchdog_reset_with_farm_set_reenters_the_image() {
        // Above the FARM window, so setting FARM does not move this code.
        const CODE: u32 = 0x8000;
        let mut flash = vec![ERASED; crate::image::FLASH_SIZE].into_boxed_slice();
        let shim = synthetic();
        flash[..shim.len()].copy_from_slice(&shim);
        flash[0x4000] = 0x5A; // SA1, which FARM hides behind the boot sector
        let entry = usize::try_from(ENTRY_ADDRESS).expect("small");
        flash[entry..entry + 4].copy_from_slice(&ljmp_flat(CODE));
        let program = [
            0x20, 0xDA, 0x0E, // JB WDCON.2,done  (WTRF: the watchdog restarted us)
            0x43, 0x8F, 0x04, // ORL CSREPR,#FARM
            0x75, 0xEB, 0xAA, // MOV TA,#0xAA
            0x75, 0xEB, 0x55, // MOV TA,#0x55
            0x75, 0xD8, 0x03, // MOV WDCON,#EWT|RWT
            0x80, 0xFE, // SJMP $  (wait for the watchdog)
        ];
        let code = usize::try_from(CODE).expect("small");
        flash[code..code + program.len()].copy_from_slice(&program);
        let done = CODE + u32::try_from(program.len()).expect("small");
        let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));

        let reached = machine
            .run_to(done, 1_000_000)
            .expect("the shim re-enters the image");
        assert!(reached, "the watchdog restart did not reach the image");
        assert_eq!(machine.take_reset(), Some(Reset::Watchdog));
        assert_eq!(machine.cpu().mode(), AddressMode::Flat);
        assert_eq!(
            machine.board().peek_code(0x4000),
            Some(0x5A),
            "the shim cleared FARM"
        );
    }

    #[test]
    fn watchdog_reset_enters_the_image_with_the_watchdog_reset_off() {
        const CODE: u32 = 0x8000;
        const WDCON: u8 = 0xD8;
        let mut flash = vec![ERASED; crate::image::FLASH_SIZE].into_boxed_slice();
        let shim = synthetic();
        flash[..shim.len()].copy_from_slice(&shim);
        let entry = usize::try_from(ENTRY_ADDRESS).expect("small");
        flash[entry..entry + 4].copy_from_slice(&ljmp_flat(CODE));
        let program = [
            0x20, 0xDA, 0x0B, // JB WDCON.2,done  (WTRF: the watchdog restarted us)
            0x75, 0xEB, 0xAA, // MOV TA,#0xAA
            0x75, 0xEB, 0x55, // MOV TA,#0x55
            0x75, 0xD8, 0x03, // MOV WDCON,#EWT|RWT
            0x80, 0xFE, // SJMP $  (wait for the watchdog)
            0x80, 0xFE, // done: SJMP $
        ];
        let code = usize::try_from(CODE).expect("small");
        flash[code..code + program.len()].copy_from_slice(&program);
        let done = CODE + u32::try_from(program.len()).expect("small") - 2;
        let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));

        let reached = machine
            .run_to(done, 1_000_000)
            .expect("the shim re-enters the image");
        assert!(reached, "the watchdog restart did not reach the image");
        assert_eq!(machine.take_reset(), Some(Reset::Watchdog));
        let wdcon = machine.board_mut().sfr_read(WDCON, SfrRead::Value);
        assert_eq!(wdcon & 0x06, 0x04, "EWT clear, WTRF kept");

        // Several 2^17-clock intervals pass without another reset.
        machine.run_to(0, 300_000).expect("the image keeps running");
        assert_eq!(machine.cpu().pc(), done);
        assert_eq!(machine.take_reset(), None);
    }

    #[test]
    fn int2_routine_grants_the_bus_and_waits() {
        let shim = synthetic();
        assert_eq!(
            listing(&shim, AddressMode::Flat, INT2_ROUTINE, 6),
            [
                "PUSH ACC",
                "ORL DBAR,#0x80",
                "MOV A,DBAR",
                "JB ACC.0,0x000085",
                "POP ACC",
                "RETI"
            ]
        );
    }
}

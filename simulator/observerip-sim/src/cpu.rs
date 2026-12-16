//! The AX11015 "1T 80390" CPU core (AX11015 datasheet §4.4).
//!
//! The core owns the registers listed in datasheet Table 10 plus the interrupt
//! enable and priority registers (§4.8.1) and the timed-access register TA (§4.9.7).
//! Every other SFR, and all program and data memory, is reached through [`Bus`].

use std::error::Error;
use std::fmt;

#[cfg(test)]
mod tests;

/// SFR addresses owned by the core (datasheet Table 9 and Table 10).
pub mod sfr {
    /// Stack pointer.
    pub const SP: u8 = 0x81;
    /// Data pointer 0, low byte.
    pub const DPL0: u8 = 0x82;
    /// Data pointer 0, high byte.
    pub const DPH0: u8 = 0x83;
    /// Data pointer 1, low byte.
    pub const DPL1: u8 = 0x84;
    /// Data pointer 1, high byte.
    pub const DPH1: u8 = 0x85;
    /// Data pointer select.
    pub const DPS: u8 = 0x86;
    /// Power configuration.
    pub const PCON: u8 = 0x87;
    /// Clock control.
    pub const CKCON: u8 = 0x8E;
    /// Program memory wait states.
    pub const WTST: u8 = 0x92;
    /// Data pointer 0, extended byte.
    pub const DPX0: u8 = 0x93;
    /// Data pointer 1, extended byte.
    pub const DPX1: u8 = 0x95;
    /// Address control (timed access).
    pub const ACON: u8 = 0x9D;
    /// Port 2, which supplies address bits 15:8 for `MOVX @Ri`.
    pub const P2: u8 = 0xA0;
    /// Interrupt enable.
    pub const IE: u8 = 0xA8;
    /// Interrupt priority.
    pub const IP: u8 = 0xB8;
    /// Program status word.
    pub const PSW: u8 = 0xD0;
    /// Watchdog control (timed access, owned by the watchdog peripheral).
    pub const WDCON: u8 = 0xD8;
    /// Accumulator.
    pub const ACC: u8 = 0xE0;
    /// Extended interrupt enable.
    pub const EIE: u8 = 0xE8;
    /// `MOVX @Ri` extended address byte.
    pub const MXAX: u8 = 0xEA;
    /// Timed access.
    pub const TA: u8 = 0xEB;
    /// B register.
    pub const B: u8 = 0xF0;
    /// Extended interrupt priority.
    pub const EIP: u8 = 0xF8;
}

/// Lowest program address served by flash rather than the 16 KB program SRAM
/// (datasheet §4.4.3, "Program Memory Wait-state").
const PROGRAM_SRAM_END: u32 = 0x4000;
const PSW_CY: u8 = 0x80;
const PSW_AC: u8 = 0x40;
const PSW_OV: u8 = 0x04;
const PSW_P: u8 = 0x01;
const ACON_AM: u8 = 0x02;
const PCON_PWE: u8 = 0x10;
const IE_EA: u8 = 0x80;
const DPS_SEL: u8 = 0x01;
const DPS_TSL: u8 = 0x20;
const DPS_ID0: u8 = 0x40;
const DPS_ID1: u8 = 0x80;

/// Program and data addressing mode, selected by ACON.AM (datasheet §4.4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AddressMode {
    /// 16-bit addressing, the mode after reset.
    Large,
    /// 24-bit contiguous addressing.
    Flat,
}

/// Interrupt sources in natural priority order (datasheet Table 18).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Interrupt {
    /// External interrupt pin INT0, vector `0x03`.
    Int0,
    /// Timer 0 overflow, vector `0x0B`.
    Timer0,
    /// External interrupt pin INT1, vector `0x13`.
    Int1,
    /// Timer 1 overflow, vector `0x1B`.
    Timer1,
    /// UART 0, vector `0x23`.
    Uart0,
    /// Timer 2, vector `0x2B`.
    Timer2,
    /// UART 1, vector `0x33`.
    Uart1,
    /// DMA bus request from the memory arbiter, vector `0x3B`.
    Int2,
    /// Programmable counter array, vector `0x43`.
    Int3,
    /// Peripheral summary (TOE, MAC/PHY, I2C, SPI, …), vector `0x4B`.
    Int4,
    /// Software DMA complete and millisecond timer, vector `0x53`.
    Int5,
    /// Wake-up from STOP, vector `0x5B`.
    Int6,
    /// Watchdog, vector `0x63`.
    Watchdog,
}

impl Interrupt {
    /// Every source, in natural priority order.
    pub const ALL: [Self; 13] = [
        Self::Int0,
        Self::Timer0,
        Self::Int1,
        Self::Timer1,
        Self::Uart0,
        Self::Timer2,
        Self::Uart1,
        Self::Int2,
        Self::Int3,
        Self::Int4,
        Self::Int5,
        Self::Int6,
        Self::Watchdog,
    ];

    const fn index(self) -> u8 {
        self as u8
    }

    /// The hardware vector address.
    #[must_use]
    pub const fn vector(self) -> u8 {
        0x03 + 8 * self.index()
    }

    /// The source whose hardware vector is `vector`, if any.
    #[must_use]
    pub fn from_vector(vector: u8) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|source| source.vector() == vector)
    }

    /// Enable and priority bits: `(register is IE/IP, bit mask)`.
    const fn control_bit(self) -> (ControlRegister, u8) {
        let index = self.index();
        if index < 7 {
            (ControlRegister::Standard, 1 << index)
        } else {
            (ControlRegister::Extended, 1 << (index - 7))
        }
    }
}

impl fmt::Display for Interrupt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?} (vector {:#04x})", self.vector())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlRegister {
    Standard,
    Extended,
}

/// A set of pending interrupt requests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct InterruptSet(u16);

impl InterruptSet {
    /// No requests.
    pub const EMPTY: Self = Self(0);

    /// Adds `source` to the set.
    pub fn insert(&mut self, source: Interrupt) {
        self.0 |= 1 << source.index();
    }

    /// Returns the set with `source` added.
    #[must_use]
    pub fn with(mut self, source: Interrupt) -> Self {
        self.insert(source);
        self
    }

    /// Whether `source` is requested.
    #[must_use]
    pub const fn contains(self, source: Interrupt) -> bool {
        self.0 & (1 << source.index()) != 0
    }

    /// Whether no source is requested.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// How an instruction uses an SFR value it reads.
///
/// Read-modify-write instructions read a port's output latch, other reads its pins
/// (standard 8051 behavior, assumed by datasheet §4.13 "100% software compatible").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SfrRead {
    /// An ordinary read.
    Value,
    /// The read half of a read-modify-write instruction.
    Latch,
}

/// Whether a write happens inside an open timed-access window (datasheet §4.9.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SfrWrite {
    /// An ordinary write.
    Normal,
    /// The instruction immediately follows `TA = 0xAA, 0x55`.
    Timed,
}

/// Memory and peripheral access for the core.
pub trait Bus {
    /// Reads program memory (instruction fetch and `MOVC`).
    fn code_read(&mut self, address: u32) -> u8;

    /// Writes program memory through `MOVX` while PCON.PWE is set (datasheet §4.4.3).
    fn code_write(&mut self, address: u32, value: u8);

    /// Reads external data memory.
    fn xdata_read(&mut self, address: u32) -> u8;

    /// Writes external data memory.
    fn xdata_write(&mut self, address: u32, value: u8);

    /// Reads an SFR that the core does not own.
    fn sfr_read(&mut self, address: u8, kind: SfrRead) -> u8;

    /// Writes an SFR that the core does not own.
    fn sfr_write(&mut self, address: u8, value: u8, access: SfrWrite);

    /// Interrupt request flags currently raised by peripherals.
    fn interrupt_requests(&mut self) -> InterruptSet;

    /// Called when the core vectors to `source`, so flags that the datasheet says are
    /// cleared by hardware on entry (Table 18, "Flag resets: Hardware") can be cleared.
    fn interrupt_taken(&mut self, source: Interrupt);
}

/// What a call to [`Cpu::step`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Executed the instruction that started at this address.
    Instruction {
        /// Address of the opcode.
        pc: u32,
        /// The opcode byte.
        opcode: u8,
    },
    /// Vectored to an interrupt service routine instead of executing.
    Interrupt(Interrupt),
}

/// An instruction the core cannot execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UndefinedOpcodeError {
    /// Address of the opcode.
    pub pc: u32,
    /// The opcode byte.
    pub opcode: u8,
}

impl fmt::Display for UndefinedOpcodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "undefined opcode {:#04x} at {:#08x}",
            self.opcode, self.pc
        )
    }
}

impl Error for UndefinedOpcodeError {}

/// The architectural register state, for traces and comparison with other simulators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Registers {
    /// Program counter.
    pub pc: u32,
    /// Accumulator.
    pub acc: u8,
    /// B register.
    pub b: u8,
    /// Program status word, with the parity bit computed from ACC.
    pub psw: u8,
    /// Stack pointer.
    pub sp: u8,
    /// R0–R7 of the selected bank.
    pub r: [u8; 8],
    /// DPX0:DPH0:DPL0.
    pub dptr0: u32,
    /// DPX1:DPH1:DPL1.
    pub dptr1: u32,
    /// Data pointer select.
    pub dps: u8,
    /// Addressing mode.
    pub mode: AddressMode,
}

impl fmt::Display for Registers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PC={:06X} A={:02X} B={:02X} PSW={:02X} SP={:02X} R={:02X?} DPTR0={:06X} DPTR1={:06X} DPS={:02X} {:?}",
            self.pc,
            self.acc,
            self.b,
            self.psw,
            self.sp,
            self.r,
            self.dptr0,
            self.dptr1,
            self.dps,
            self.mode
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DataPointer {
    low: u8,
    high: u8,
    ext: u8,
}

impl DataPointer {
    fn value(self) -> u32 {
        u32::from(self.ext) << 16 | u32::from(self.high) << 8 | u32::from(self.low)
    }

    fn set(&mut self, value: u32) {
        let [low, high, ext, _] = value.to_le_bytes();
        self.low = low;
        self.high = high;
        self.ext = ext;
    }
}

/// Timed-access sequencing for TA (datasheet §4.9.7).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TimedAccess {
    /// `0xAA` was the last value written to TA.
    armed: bool,
    /// `0x55` followed `0xAA`; the next instruction may write a protected register.
    open_next: bool,
    /// The current instruction may write a protected register.
    open: bool,
}

/// Priority levels of the two-level interrupt controller (datasheet §4.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Low,
    High,
}

/// The CPU core state.
#[derive(Clone)]
pub struct Cpu {
    pc: u32,
    iram: [u8; 256],
    acc: u8,
    b: u8,
    psw: u8,
    sp: u8,
    dptr: [DataPointer; 2],
    dps: u8,
    pcon: u8,
    ckcon: u8,
    wtst: u8,
    acon: u8,
    mxax: u8,
    ie: u8,
    ip: u8,
    eie: u8,
    eip: u8,
    timed: TimedAccess,
    in_service: [bool; 2],
    hold_interrupts: bool,
    clocks: u64,
    instructions: u64,
}

impl fmt::Debug for Cpu {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cpu")
            .field("registers", &self.registers())
            .field("clocks", &self.clocks)
            .field("instructions", &self.instructions)
            .finish_non_exhaustive()
    }
}

impl Default for Cpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Cpu {
    /// A core in its power-on reset state (datasheet register reset values).
    #[must_use]
    pub fn new() -> Self {
        Self {
            pc: 0,
            iram: [0; 256],
            acc: 0,
            b: 0,
            psw: 0,
            sp: 0x07,
            dptr: [DataPointer::default(); 2],
            dps: 0,
            pcon: 0,
            ckcon: 0x07,
            wtst: 0x07,
            acon: 0,
            mxax: 0,
            ie: 0,
            ip: 0,
            eie: 0,
            eip: 0,
            timed: TimedAccess::default(),
            in_service: [false; 2],
            hold_interrupts: false,
            clocks: 0,
            instructions: 0,
        }
    }

    /// Resets the core registers while keeping internal RAM. Every reset does this,
    /// a watchdog reset included, because Table 9 marks all of them, the interrupt
    /// controls and TA too, as CPU core related.
    ///
    /// The datasheet does not say internal RAM is cleared by a reset; the startup code
    /// at `CODE 0x009A52` clears it explicitly.
    pub fn reset(&mut self) {
        let iram = self.iram;
        let clocks = self.clocks;
        let instructions = self.instructions;
        *self = Self::new();
        self.iram = iram;
        self.clocks = clocks;
        self.instructions = instructions;
    }

    /// The program counter.
    #[must_use]
    pub fn pc(&self) -> u32 {
        self.pc
    }

    /// Sets the program counter.
    pub fn set_pc(&mut self, pc: u32) {
        self.pc = pc & self.pc_mask();
    }

    /// The addressing mode selected by ACON.
    #[must_use]
    pub fn mode(&self) -> AddressMode {
        if self.acon & ACON_AM == 0 {
            AddressMode::Large
        } else {
            AddressMode::Flat
        }
    }

    /// Selects an addressing mode directly, bypassing timed access.
    pub fn set_mode(&mut self, mode: AddressMode) {
        match mode {
            AddressMode::Large => self.acon &= !ACON_AM,
            AddressMode::Flat => self.acon |= ACON_AM,
        }
        self.set_pc(self.pc);
    }

    /// The 256 bytes of internal data memory.
    #[must_use]
    pub fn iram(&self) -> &[u8; 256] {
        &self.iram
    }

    /// Mutable internal data memory, for loading test state.
    pub fn iram_mut(&mut self) -> &mut [u8; 256] {
        &mut self.iram
    }

    /// The clock control register, which also configures timers and the watchdog.
    #[must_use]
    pub fn ckcon(&self) -> u8 {
        self.ckcon
    }

    /// The power configuration register, which also holds the UART SMOD bits.
    #[must_use]
    pub fn pcon(&self) -> u8 {
        self.pcon
    }

    /// The interrupt enable register.
    #[must_use]
    pub fn ie(&self) -> u8 {
        self.ie
    }

    /// The extended interrupt enable register.
    #[must_use]
    pub fn eie(&self) -> u8 {
        self.eie
    }

    /// System clocks consumed so far.
    #[must_use]
    pub fn clocks(&self) -> u64 {
        self.clocks
    }

    /// Adds idle clocks, for example while the core is stopped.
    pub fn add_clocks(&mut self, clocks: u64) {
        self.clocks += clocks;
    }

    /// Instructions executed so far.
    #[must_use]
    pub fn instructions(&self) -> u64 {
        self.instructions
    }

    /// A snapshot of the architectural registers.
    #[must_use]
    pub fn registers(&self) -> Registers {
        let base = self.bank_base();
        let mut r = [0; 8];
        r.copy_from_slice(&self.iram[base..base + 8]);
        Registers {
            pc: self.pc,
            acc: self.acc,
            b: self.b,
            psw: self.psw_value(),
            sp: self.sp,
            r,
            dptr0: self.dptr[0].value(),
            dptr1: self.dptr[1].value(),
            dps: self.dps,
            mode: self.mode(),
        }
    }

    /// Executes one instruction, or vectors to one pending interrupt.
    ///
    /// # Errors
    ///
    /// Returns an error, without changing state, if the opcode at PC is undefined.
    pub fn step<B: Bus>(&mut self, bus: &mut B) -> Result<Step, UndefinedOpcodeError> {
        if std::mem::take(&mut self.hold_interrupts) {
            // One instruction must follow RETI or an IE/IP write before vectoring.
        } else if let Some(source) = self.pending_interrupt(bus) {
            self.vector_to(bus, source);
            return Ok(Step::Interrupt(source));
        }

        self.timed.open = std::mem::take(&mut self.timed.open_next);
        let pc = self.pc;
        let start_clocks = self.clocks;
        let opcode = self.fetch(bus);
        if let Err(error) = self.execute(bus, opcode, pc) {
            self.pc = pc;
            self.clocks = start_clocks;
            return Err(error);
        }
        self.timed.open = false;
        self.instructions += 1;
        Ok(Step::Instruction { pc, opcode })
    }

    fn pc_mask(&self) -> u32 {
        match self.mode() {
            AddressMode::Large => 0xFFFF,
            AddressMode::Flat => 0xFF_FFFF,
        }
    }

    fn bank_base(&self) -> usize {
        usize::from(self.psw & 0x18)
    }

    fn psw_value(&self) -> u8 {
        let parity = u8::from(self.acc.count_ones() % 2 == 1);
        (self.psw & !PSW_P) | parity
    }

    fn carry(&self) -> bool {
        self.psw & PSW_CY != 0
    }

    fn set_flag(&mut self, flag: u8, value: bool) {
        if value {
            self.psw |= flag;
        } else {
            self.psw &= !flag;
        }
    }

    fn fetch<B: Bus>(&mut self, bus: &mut B) -> u8 {
        let byte = self.read_code(bus, self.pc);
        self.pc = (self.pc + 1) & self.pc_mask();
        byte
    }

    fn read_code<B: Bus>(&mut self, bus: &mut B, address: u32) -> u8 {
        self.clocks += self.program_access_clocks(address);
        bus.code_read(address)
    }

    fn program_access_clocks(&self, address: u32) -> u64 {
        // Datasheet §4.4.3 and Figure 146: the program bus uses WTST + 1 clocks
        // for both reads and writes. Internal program SRAM has no wait states.
        if address < PROGRAM_SRAM_END {
            1
        } else {
            u64::from(self.wtst & 0x07) + 1
        }
    }

    fn fetch_rel<B: Bus>(&mut self, bus: &mut B) -> i8 {
        i8::from_ne_bytes([self.fetch(bus)])
    }

    fn jump_relative(&mut self, offset: i8) {
        self.pc = self.pc.wrapping_add_signed(i32::from(offset)) & self.pc_mask();
        self.clocks += 1;
    }

    fn reg(&self, n: u8) -> u8 {
        self.iram[self.bank_base() + usize::from(n & 7)]
    }

    fn set_reg(&mut self, n: u8, value: u8) {
        let index = self.bank_base() + usize::from(n & 7);
        self.iram[index] = value;
    }

    fn indirect_address(&self, opcode: u8) -> usize {
        usize::from(self.reg(opcode & 1))
    }

    fn read_direct<B: Bus>(&mut self, bus: &mut B, address: u8, kind: SfrRead) -> u8 {
        if address < 0x80 {
            self.iram[usize::from(address)]
        } else {
            self.read_sfr(bus, address, kind)
        }
    }

    fn write_direct<B: Bus>(&mut self, bus: &mut B, address: u8, value: u8) {
        if address < 0x80 {
            self.iram[usize::from(address)] = value;
        } else {
            self.write_sfr(bus, address, value);
        }
    }

    fn read_sfr<B: Bus>(&mut self, bus: &mut B, address: u8, kind: SfrRead) -> u8 {
        match address {
            sfr::SP => self.sp,
            sfr::DPL0 => self.dptr[0].low,
            sfr::DPH0 => self.dptr[0].high,
            sfr::DPL1 => self.dptr[1].low,
            sfr::DPH1 => self.dptr[1].high,
            sfr::DPS => self.dps,
            sfr::PCON => self.pcon,
            sfr::CKCON => self.ckcon,
            sfr::WTST => self.wtst,
            sfr::DPX0 => self.dptr[0].ext,
            sfr::DPX1 => self.dptr[1].ext,
            sfr::ACON => self.acon,
            sfr::IE => self.ie,
            sfr::IP => self.ip,
            sfr::PSW => self.psw_value(),
            sfr::ACC => self.acc,
            sfr::EIE => self.eie,
            sfr::MXAX => self.mxax,
            sfr::B => self.b,
            sfr::EIP => self.eip,
            _ => bus.sfr_read(address, kind),
        }
    }

    fn write_sfr<B: Bus>(&mut self, bus: &mut B, address: u8, value: u8) {
        match address {
            sfr::SP => self.sp = value,
            sfr::DPL0 => self.dptr[0].low = value,
            sfr::DPH0 => self.dptr[0].high = value,
            sfr::DPL1 => self.dptr[1].low = value,
            sfr::DPH1 => self.dptr[1].high = value,
            sfr::DPS => self.dps = value & (DPS_SEL | DPS_TSL | DPS_ID0 | DPS_ID1),
            sfr::PCON => self.pcon = value,
            sfr::CKCON => self.ckcon = value,
            sfr::WTST => self.wtst = value,
            sfr::DPX0 => self.dptr[0].ext = value,
            sfr::DPX1 => self.dptr[1].ext = value,
            sfr::ACON => {
                if self.timed.open {
                    self.acon = value;
                    self.set_pc(self.pc);
                }
            }
            sfr::IE => {
                self.ie = value;
                self.hold_interrupts = true;
            }
            sfr::IP => {
                self.ip = value;
                self.hold_interrupts = true;
            }
            sfr::PSW => self.psw = value,
            sfr::ACC => self.acc = value,
            sfr::EIE => {
                self.eie = value;
                self.hold_interrupts = true;
            }
            sfr::MXAX => self.mxax = value,
            sfr::TA => {
                if value == 0x55 && self.timed.armed {
                    self.timed.open_next = true;
                    self.timed.armed = false;
                } else {
                    self.timed.armed = value == 0xAA;
                }
            }
            sfr::B => self.b = value,
            sfr::EIP => {
                self.eip = value;
                self.hold_interrupts = true;
            }
            _ => {
                let access = if self.timed.open {
                    SfrWrite::Timed
                } else {
                    SfrWrite::Normal
                };
                bus.sfr_write(address, value, access);
            }
        }
    }

    fn bit_location(bit: u8) -> (u8, u8) {
        if bit < 0x80 {
            (0x20 + bit / 8, 1 << (bit % 8))
        } else {
            (bit & 0xF8, 1 << (bit & 7))
        }
    }

    fn read_bit<B: Bus>(&mut self, bus: &mut B, bit: u8) -> bool {
        let (address, mask) = Self::bit_location(bit);
        self.read_direct(bus, address, SfrRead::Value) & mask != 0
    }

    fn write_bit<B: Bus>(&mut self, bus: &mut B, bit: u8, value: bool) {
        let (address, mask) = Self::bit_location(bit);
        let byte = self.read_direct(bus, address, SfrRead::Latch);
        let byte = if value { byte | mask } else { byte & !mask };
        self.write_direct(bus, address, byte);
    }

    fn push(&mut self, value: u8) {
        self.sp = self.sp.wrapping_add(1);
        self.iram[usize::from(self.sp)] = value;
    }

    fn pop(&mut self) -> u8 {
        let value = self.iram[usize::from(self.sp)];
        self.sp = self.sp.wrapping_sub(1);
        value
    }

    fn push_pc(&mut self, pc: u32) {
        let [low, high, ext, _] = pc.to_le_bytes();
        self.push(low);
        self.push(high);
        if self.mode() == AddressMode::Flat {
            self.push(ext);
        }
    }

    fn pop_pc(&mut self) -> u32 {
        let ext = if self.mode() == AddressMode::Flat {
            self.pop()
        } else {
            0
        };
        let high = self.pop();
        let low = self.pop();
        u32::from_le_bytes([low, high, ext, 0])
    }

    fn fetch_address<B: Bus>(&mut self, bus: &mut B) -> u32 {
        let mut address = 0;
        let bytes = match self.mode() {
            AddressMode::Large => 2,
            AddressMode::Flat => 3,
        };
        for _ in 0..bytes {
            address = address << 8 | u32::from(self.fetch(bus));
        }
        address
    }

    /// Target of AJMP/ACALL: 11-bit in LARGE mode, 19-bit in FLAT mode.
    fn fetch_absolute<B: Bus>(&mut self, bus: &mut B, opcode: u8) -> u32 {
        let page = u32::from(opcode >> 5);
        match self.mode() {
            AddressMode::Large => {
                let low = u32::from(self.fetch(bus));
                (self.pc & 0xF800) | page << 8 | low
            }
            AddressMode::Flat => {
                let high = u32::from(self.fetch(bus));
                let low = u32::from(self.fetch(bus));
                (self.pc & 0xF8_0000) | page << 16 | high << 8 | low
            }
        }
    }

    fn selected_dptr(&self) -> usize {
        usize::from(self.dps & DPS_SEL)
    }

    /// DPTR as used by `MOVX`, which always includes the extended byte (§4.4.3).
    fn dptr_data_address(&self) -> u32 {
        self.dptr[self.selected_dptr()].value()
    }

    /// DPTR as used for program memory: 16-bit in LARGE mode.
    fn dptr_code_address(&self) -> u32 {
        let value = self.dptr[self.selected_dptr()].value();
        match self.mode() {
            AddressMode::Large => value & 0xFFFF,
            AddressMode::Flat => value,
        }
    }

    fn toggle_dptr_select(&mut self) {
        if self.dps & DPS_TSL != 0 {
            self.dps ^= DPS_SEL;
        }
    }

    fn movx_ri_address<B: Bus>(&mut self, bus: &mut B, opcode: u8) -> u32 {
        let page = self.read_sfr(bus, sfr::P2, SfrRead::Latch);
        u32::from(self.mxax) << 16 | u32::from(page) << 8 | u32::from(self.reg(opcode & 1))
    }

    fn movx_clocks(&mut self) {
        // Datasheet §4.4.3: CKCON.MD stretches MOVX strobes to MD + 1 clocks.
        self.clocks += u64::from(self.ckcon & 0x07) + 1;
    }

    fn write_movx<B: Bus>(&mut self, bus: &mut B, address: u32) {
        if self.pcon & PCON_PWE != 0 {
            let program_address = address & self.pc_mask();
            self.clocks += self.program_access_clocks(program_address);
            bus.code_write(program_address, self.acc);
        } else {
            self.movx_clocks();
            bus.xdata_write(address, self.acc);
        }
    }

    /// Operand for the ALU column of the opcode map (low nibble 4–F).
    fn alu_source<B: Bus>(&mut self, bus: &mut B, opcode: u8) -> u8 {
        match opcode & 0x0F {
            0x04 => self.fetch(bus),
            0x05 => {
                let address = self.fetch(bus);
                self.read_direct(bus, address, SfrRead::Value)
            }
            0x06 | 0x07 => {
                self.clocks += 1;
                self.iram[self.indirect_address(opcode)]
            }
            _ => self.reg(opcode),
        }
    }

    fn add(&mut self, operand: u8, carry_in: bool) {
        let carry = u8::from(carry_in);
        let a = self.acc;
        let sum = u16::from(a) + u16::from(operand) + u16::from(carry);
        let half = (a & 0x0F) + (operand & 0x0F) + carry;
        let signed =
            i16::from(a.cast_signed()) + i16::from(operand.cast_signed()) + i16::from(carry);
        self.acc = sum.to_le_bytes()[0];
        self.set_flag(PSW_CY, sum > 0xFF);
        self.set_flag(PSW_AC, half > 0x0F);
        self.set_flag(PSW_OV, !(-128..=127).contains(&signed));
    }

    fn subtract_with_borrow(&mut self, operand: u8) {
        let borrow = u8::from(self.carry());
        let a = self.acc;
        let difference = i16::from(a) - i16::from(operand) - i16::from(borrow);
        let half = i16::from(a & 0x0F) - i16::from(operand & 0x0F) - i16::from(borrow);
        let signed =
            i16::from(a.cast_signed()) - i16::from(operand.cast_signed()) - i16::from(borrow);
        self.acc = difference.to_le_bytes()[0];
        self.set_flag(PSW_CY, difference < 0);
        self.set_flag(PSW_AC, half < 0);
        self.set_flag(PSW_OV, !(-128..=127).contains(&signed));
    }

    fn logic<B: Bus>(&mut self, bus: &mut B, opcode: u8, op: fn(u8, u8) -> u8) {
        match opcode & 0x0F {
            0x02 => {
                let address = self.fetch(bus);
                let value = self.read_direct(bus, address, SfrRead::Latch);
                let result = op(value, self.acc);
                self.write_direct(bus, address, result);
            }
            0x03 => {
                let address = self.fetch(bus);
                let immediate = self.fetch(bus);
                let value = self.read_direct(bus, address, SfrRead::Latch);
                self.write_direct(bus, address, op(value, immediate));
            }
            _ => {
                let operand = self.alu_source(bus, opcode);
                self.acc = op(self.acc, operand);
            }
        }
    }

    fn compare_and_jump(&mut self, left: u8, right: u8, offset: i8) {
        self.set_flag(PSW_CY, left < right);
        if left != right {
            self.jump_relative(offset);
        }
    }

    fn decimal_adjust(&mut self) {
        let mut value = u16::from(self.acc);
        if value & 0x0F > 9 || self.psw & PSW_AC != 0 {
            value += 0x06;
            if value > 0xFF {
                self.psw |= PSW_CY;
            }
        }
        if (value & 0xF0) > 0x90 || self.carry() {
            value += 0x60;
            if value > 0xFF {
                self.psw |= PSW_CY;
            }
        }
        self.acc = value.to_le_bytes()[0];
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per 8051 opcode group reads best as a single table"
    )]
    fn execute<B: Bus>(
        &mut self,
        bus: &mut B,
        opcode: u8,
        pc: u32,
    ) -> Result<(), UndefinedOpcodeError> {
        match opcode {
            0x00 => {}
            op if op & 0x1F == 0x01 => {
                self.pc = self.fetch_absolute(bus, op);
            }
            op if op & 0x1F == 0x11 => {
                let target = self.fetch_absolute(bus, op);
                self.push_pc(self.pc);
                self.pc = target;
                self.clocks += 2;
            }
            0x02 => {
                self.pc = self.fetch_address(bus);
            }
            0x12 => {
                let target = self.fetch_address(bus);
                self.push_pc(self.pc);
                self.pc = target;
                self.clocks += 2;
            }
            0x03 => self.acc = self.acc.rotate_right(1),
            0x13 => {
                let carry = self.acc & 1 != 0;
                self.acc = self.acc >> 1 | u8::from(self.carry()) << 7;
                self.set_flag(PSW_CY, carry);
            }
            0x23 => self.acc = self.acc.rotate_left(1),
            0x33 => {
                let carry = self.acc & 0x80 != 0;
                self.acc = self.acc << 1 | u8::from(self.carry());
                self.set_flag(PSW_CY, carry);
            }
            0x04 => self.acc = self.acc.wrapping_add(1),
            0x14 => self.acc = self.acc.wrapping_sub(1),
            0x05 | 0x15 => {
                let address = self.fetch(bus);
                let value = self.read_direct(bus, address, SfrRead::Latch);
                let value = if opcode == 0x05 {
                    value.wrapping_add(1)
                } else {
                    value.wrapping_sub(1)
                };
                self.write_direct(bus, address, value);
            }
            0x06 | 0x07 | 0x16 | 0x17 => {
                let address = self.indirect_address(opcode);
                self.iram[address] = if opcode < 0x10 {
                    self.iram[address].wrapping_add(1)
                } else {
                    self.iram[address].wrapping_sub(1)
                };
            }
            0x08..=0x0F => self.set_reg(opcode, self.reg(opcode).wrapping_add(1)),
            0x18..=0x1F => self.set_reg(opcode, self.reg(opcode).wrapping_sub(1)),
            0x10 => {
                let bit = self.fetch(bus);
                let offset = self.fetch_rel(bus);
                let (address, mask) = Self::bit_location(bit);
                let value = self.read_direct(bus, address, SfrRead::Latch);
                if value & mask != 0 {
                    self.write_direct(bus, address, value & !mask);
                    self.jump_relative(offset);
                }
            }
            0x20 | 0x30 => {
                let bit = self.fetch(bus);
                let offset = self.fetch_rel(bus);
                let set = self.read_bit(bus, bit);
                if set == (opcode == 0x20) {
                    self.jump_relative(offset);
                }
            }
            0x22 => {
                self.pc = self.pop_pc() & self.pc_mask();
                self.clocks += 2;
            }
            0x32 => {
                self.pc = self.pop_pc() & self.pc_mask();
                if self.in_service[1] {
                    self.in_service[1] = false;
                } else {
                    self.in_service[0] = false;
                }
                self.hold_interrupts = true;
                self.clocks += 2;
            }
            0x24..=0x2F => {
                let operand = self.alu_source(bus, opcode);
                self.add(operand, false);
            }
            0x34..=0x3F => {
                let operand = self.alu_source(bus, opcode);
                let carry = self.carry();
                self.add(operand, carry);
            }
            0x40 | 0x50 | 0x60 | 0x70 | 0x80 => {
                let offset = self.fetch_rel(bus);
                let taken = match opcode {
                    0x40 => self.carry(),
                    0x50 => !self.carry(),
                    0x60 => self.acc == 0,
                    0x70 => self.acc != 0,
                    _ => true,
                };
                if taken {
                    self.jump_relative(offset);
                }
            }
            0x42..=0x4F => self.logic(bus, opcode, |a, b| a | b),
            0x52..=0x5F => self.logic(bus, opcode, |a, b| a & b),
            0x62..=0x6F => self.logic(bus, opcode, |a, b| a ^ b),
            0x72 | 0x82 | 0xA0 | 0xB0 => {
                let bit = self.fetch(bus);
                let value = self.read_bit(bus, bit);
                let carry = match opcode {
                    0x72 => self.carry() || value,
                    0x82 => self.carry() && value,
                    0xA0 => self.carry() || !value,
                    _ => self.carry() && !value,
                };
                self.set_flag(PSW_CY, carry);
            }
            0x73 => {
                self.pc = (self.dptr_code_address() + u32::from(self.acc)) & self.pc_mask();
                self.clocks += 1;
            }
            0x74 => self.acc = self.fetch(bus),
            0x75 => {
                let address = self.fetch(bus);
                let value = self.fetch(bus);
                self.write_direct(bus, address, value);
            }
            0x76 | 0x77 => {
                let value = self.fetch(bus);
                let address = self.indirect_address(opcode);
                self.iram[address] = value;
            }
            0x78..=0x7F => {
                let value = self.fetch(bus);
                self.set_reg(opcode, value);
            }
            0x83 => {
                let address = (self.pc + u32::from(self.acc)) & self.pc_mask();
                self.acc = self.read_code(bus, address);
            }
            0x84 => {
                // Division by zero leaves A and B unchanged and sets OV.
                let quotient = self.acc.checked_div(self.b);
                if let Some(quotient) = quotient {
                    self.b = self.acc % self.b;
                    self.acc = quotient;
                }
                self.set_flag(PSW_OV, quotient.is_none());
                self.set_flag(PSW_CY, false);
                self.clocks += 5;
            }
            0x85 => {
                let source = self.fetch(bus);
                let destination = self.fetch(bus);
                let value = self.read_direct(bus, source, SfrRead::Value);
                self.write_direct(bus, destination, value);
            }
            0x86 | 0x87 => {
                let address = self.fetch(bus);
                let value = self.iram[self.indirect_address(opcode)];
                self.write_direct(bus, address, value);
            }
            0x88..=0x8F => {
                let address = self.fetch(bus);
                let value = self.reg(opcode);
                self.write_direct(bus, address, value);
            }
            0x90 => {
                let value = self.fetch_address(bus);
                let selected = self.selected_dptr();
                match self.mode() {
                    AddressMode::Large => {
                        let [low, high, _, _] = value.to_le_bytes();
                        self.dptr[selected].low = low;
                        self.dptr[selected].high = high;
                    }
                    AddressMode::Flat => self.dptr[selected].set(value),
                }
                self.toggle_dptr_select();
            }
            0x92 => {
                let bit = self.fetch(bus);
                let carry = self.carry();
                self.write_bit(bus, bit, carry);
            }
            0x93 => {
                let address = (self.dptr_code_address() + u32::from(self.acc)) & self.pc_mask();
                self.acc = self.read_code(bus, address);
                self.toggle_dptr_select();
            }
            0x94..=0x9F => {
                let operand = self.alu_source(bus, opcode);
                self.subtract_with_borrow(operand);
            }
            0xA2 => {
                let bit = self.fetch(bus);
                let value = self.read_bit(bus, bit);
                self.set_flag(PSW_CY, value);
            }
            0xA3 => {
                let selected = self.selected_dptr();
                let decrement = self.dps & if selected == 0 { DPS_ID0 } else { DPS_ID1 } != 0;
                let mask = match self.mode() {
                    AddressMode::Large => 0xFFFF,
                    AddressMode::Flat => 0xFF_FFFF,
                };
                let current = self.dptr[selected].value();
                let next = if decrement {
                    current.wrapping_sub(1)
                } else {
                    current.wrapping_add(1)
                };
                let next = (current & !mask) | (next & mask);
                self.dptr[selected].set(next);
                self.toggle_dptr_select();
            }
            0xA4 => {
                let product = u16::from(self.acc) * u16::from(self.b);
                let [low, high] = product.to_le_bytes();
                self.acc = low;
                self.b = high;
                self.set_flag(PSW_CY, false);
                self.set_flag(PSW_OV, product > 0xFF);
                self.clocks += 1;
            }
            0xA6 | 0xA7 => {
                let address = self.fetch(bus);
                let value = self.read_direct(bus, address, SfrRead::Value);
                let target = self.indirect_address(opcode);
                self.iram[target] = value;
            }
            0xA8..=0xAF => {
                let address = self.fetch(bus);
                let value = self.read_direct(bus, address, SfrRead::Value);
                self.set_reg(opcode, value);
            }
            0xB2 => {
                let bit = self.fetch(bus);
                let (address, mask) = Self::bit_location(bit);
                let value = self.read_direct(bus, address, SfrRead::Latch);
                self.write_direct(bus, address, value ^ mask);
            }
            0xB3 => self.psw ^= PSW_CY,
            0xB4 => {
                let immediate = self.fetch(bus);
                let offset = self.fetch_rel(bus);
                self.compare_and_jump(self.acc, immediate, offset);
            }
            0xB5 => {
                let address = self.fetch(bus);
                let offset = self.fetch_rel(bus);
                let value = self.read_direct(bus, address, SfrRead::Value);
                self.compare_and_jump(self.acc, value, offset);
            }
            0xB6 | 0xB7 => {
                let immediate = self.fetch(bus);
                let offset = self.fetch_rel(bus);
                let value = self.iram[self.indirect_address(opcode)];
                self.compare_and_jump(value, immediate, offset);
            }
            0xB8..=0xBF => {
                let immediate = self.fetch(bus);
                let offset = self.fetch_rel(bus);
                self.compare_and_jump(self.reg(opcode), immediate, offset);
            }
            0xC0 => {
                let address = self.fetch(bus);
                let value = self.read_direct(bus, address, SfrRead::Value);
                self.push(value);
            }
            0xD0 => {
                let address = self.fetch(bus);
                let value = self.pop();
                self.write_direct(bus, address, value);
            }
            0xC2 | 0xD2 => {
                let bit = self.fetch(bus);
                self.write_bit(bus, bit, opcode == 0xD2);
            }
            0xC3 => self.set_flag(PSW_CY, false),
            0xD3 => self.set_flag(PSW_CY, true),
            0xC4 => self.acc = self.acc.rotate_left(4),
            0xC5 => {
                let address = self.fetch(bus);
                let value = self.read_direct(bus, address, SfrRead::Value);
                let acc = self.acc;
                self.write_direct(bus, address, acc);
                self.acc = value;
                self.clocks += 1;
            }
            0xC6 | 0xC7 => {
                let address = self.indirect_address(opcode);
                std::mem::swap(&mut self.acc, &mut self.iram[address]);
                self.clocks += 1;
            }
            0xC8..=0xCF => {
                let value = self.reg(opcode);
                let acc = self.acc;
                self.set_reg(opcode, acc);
                self.acc = value;
                self.clocks += 1;
            }
            0xD4 => self.decimal_adjust(),
            0xD5 => {
                let address = self.fetch(bus);
                let offset = self.fetch_rel(bus);
                let value = self
                    .read_direct(bus, address, SfrRead::Latch)
                    .wrapping_sub(1);
                self.write_direct(bus, address, value);
                if value != 0 {
                    self.jump_relative(offset);
                }
            }
            0xD6 | 0xD7 => {
                let address = self.indirect_address(opcode);
                let memory = self.iram[address];
                self.iram[address] = (memory & 0xF0) | (self.acc & 0x0F);
                self.acc = (self.acc & 0xF0) | (memory & 0x0F);
            }
            0xD8..=0xDF => {
                let offset = self.fetch_rel(bus);
                let value = self.reg(opcode).wrapping_sub(1);
                self.set_reg(opcode, value);
                if value != 0 {
                    self.jump_relative(offset);
                }
            }
            0xE0 => {
                let address = self.dptr_data_address();
                self.acc = bus.xdata_read(address);
                self.movx_clocks();
                self.toggle_dptr_select();
            }
            0xE2 | 0xE3 => {
                let address = self.movx_ri_address(bus, opcode);
                self.acc = bus.xdata_read(address);
                self.movx_clocks();
            }
            0xE4 => self.acc = 0,
            0xE5 => {
                let address = self.fetch(bus);
                self.acc = self.read_direct(bus, address, SfrRead::Value);
            }
            0xE6 | 0xE7 => self.acc = self.iram[self.indirect_address(opcode)],
            0xE8..=0xEF => self.acc = self.reg(opcode),
            0xF0 => {
                self.write_movx(bus, self.dptr_data_address());
                self.toggle_dptr_select();
            }
            0xF2 | 0xF3 => {
                let address = self.movx_ri_address(bus, opcode);
                self.write_movx(bus, address);
            }
            0xF4 => self.acc = !self.acc,
            0xF5 => {
                let address = self.fetch(bus);
                let acc = self.acc;
                self.write_direct(bus, address, acc);
            }
            0xF6 | 0xF7 => {
                let address = self.indirect_address(opcode);
                self.iram[address] = self.acc;
            }
            0xF8..=0xFF => {
                let acc = self.acc;
                self.set_reg(opcode, acc);
            }
            _ => return Err(UndefinedOpcodeError { pc, opcode }),
        }
        Ok(())
    }

    fn priority_level(&self, source: Interrupt) -> Level {
        let (register, mask) = source.control_bit();
        let priority = match register {
            ControlRegister::Standard => self.ip,
            ControlRegister::Extended => self.eip,
        };
        if priority & mask != 0 {
            Level::High
        } else {
            Level::Low
        }
    }

    fn enabled(&self, source: Interrupt) -> bool {
        let (register, mask) = source.control_bit();
        let enable = match register {
            ControlRegister::Standard => self.ie,
            ControlRegister::Extended => self.eie,
        };
        enable & mask != 0
    }

    fn pending_interrupt<B: Bus>(&mut self, bus: &mut B) -> Option<Interrupt> {
        if self.ie & IE_EA == 0 || self.in_service[1] {
            return None;
        }
        let requests = bus.interrupt_requests();
        if requests.is_empty() {
            return None;
        }
        let candidates = Interrupt::ALL
            .into_iter()
            .filter(|&source| requests.contains(source) && self.enabled(source));
        let mut low = None;
        for source in candidates {
            match self.priority_level(source) {
                Level::High => return Some(source),
                Level::Low => {
                    low.get_or_insert(source);
                }
            }
        }
        if self.in_service[0] { None } else { low }
    }

    fn vector_to<B: Bus>(&mut self, bus: &mut B, source: Interrupt) {
        let level = self.priority_level(source);
        self.in_service[usize::from(level == Level::High)] = true;
        self.push_pc(self.pc);
        self.pc = u32::from(source.vector());
        self.clocks += 4;
        bus.interrupt_taken(source);
    }
}

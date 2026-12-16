//! The AX11015 memory map and SFR space as the CPU core sees them.
//!
//! Program memory (datasheet §4.4.2, §4.6.3–4.6.4): the 16 KB program SRAM answers
//! `0x000000–0x003FFF` and is loaded from the lowest 16 KB of flash by the hardware
//! boot loader; `0x004000–0x07FFFF` reads the on-chip flash, except that with
//! CSREPR.FARM set, `0x004000–0x007FFF` reads flash `0x000000–0x003FFF` instead.
//! Data memory (§4.6.3, Figure 66): 32 KB of on-chip xDATA at `0x0000–0x7FFF`.
//!
//! Nothing outside those ranges is modeled. An access there records a [`Fault`] that
//! the [`Machine`](crate::machine::Machine) reports as a stop, rather than inventing a
//! value for hardware the ObserverIP board may not have.
//!
//! The Ethernet MAC, the TCP/IP offload engine and software DMA move data through
//! xDATA by DMA (§4.6.2, §4.7). A requester raises INT2 and DBAR.BUS_REQ; when
//! software sets DBAR.BUS_GR, the board runs every pending transfer, then clears
//! both bits. Requests are latched once per step, after the instruction, so a frame
//! that reaches the MAC after the grant raises a new INT2 instead of holding
//! BUS_REQ while the service routine polls it.
//!
//! EIF's INT2F and INT4F clear when the CPU vectors (p.123), so the board sets them
//! on the rising edge of their request lines: the DMA request, and the OR of the
//! peripheral interrupts that PISS1R summarizes.

use std::fmt;

use crate::cpu::{Bus, Interrupt, InterruptSet, SfrRead, SfrWrite, sfr};
use crate::flash::Flash;
use crate::image::ERASED;
use crate::periph::dma_timer::{self, DmaTimer};
use crate::periph::mac::{self, Delivery, Mac};
use crate::periph::phy::Phy;
use crate::periph::timers::{BaudSource, Timers};
use crate::periph::toe::{self, RingEnd, Toe};
use crate::periph::uart::{Port, SerialPort};
use crate::periph::watchdog::{self, Watchdog};

/// Size of the on-chip program SRAM that mirrors the lowest 16 KB of flash.
pub const PROGRAM_SRAM_SIZE: usize = 0x4000;

/// Size of the on-chip xDATA SRAM.
pub const XRAM_SIZE: usize = 0x8000;

/// Clock speed, software reset and external program memory select register.
const CSREPR: u8 = 0x8F;
/// CSREPR.0: software reset.
const CSREPR_SW_RST: u8 = 0x01;
/// CSREPR.1: software reboot.
const CSREPR_SW_RBT: u8 = 0x02;
/// CSREPR.2: flash address re-mapping of the lowest 16 KB to `0x4000–0x7FFF`.
const CSREPR_FARM: u8 = 0x04;
/// CSREPR.2–3: FARM and FAES, the bits software can set and read back.
const CSREPR_WRITABLE: u8 = 0x0C;
/// CSREPR.5 (ICD) reads 1: the simulator never loads an I2C configuration EEPROM
/// during boot, which is what that pin state reports.
const CSREPR_ICD: u8 = 0x20;

// Basic latches used by the stock firmware during startup (datasheet Table 9).
const P0: u8 = 0x80;
const P1: u8 = 0x90;
const P3: u8 = 0xB0;
/// The GPIO port latches.
const PORTS: [u8; 4] = [P0, P1, sfr::P2, P3];
/// Reset value of the P0–P3 latches, which releases the open-drain outputs
/// (datasheet p.165). The I2C command and data latches reset to 0x00 (p.231).
const PORT_RESET: u8 = 0xFF;
const I2CCIR: u8 = 0x96;
const I2CDR: u8 = 0x97;

/// DMA bus arbitration register (§4.6.2).
const DBAR: u8 = 0x9A;
const DBAR_BUS_REQ: u8 = 0x01;
const DBAR_BUS_GR: u8 = 0x80;

/// Peripheral interrupt status summary registers behind INT4 (p.124).
const PISS1R: u8 = 0x9E;
const PISS2R: u8 = 0x9F;
const PISS1R_ETH_INT: u8 = 1 << 2;
const PISS1R_TOE_INT: u8 = 1 << 3;

const PCON_PMM: u8 = 0x01;
const PCON_STOP: u8 = 0x02;

const SCON0: u8 = 0x98;
const SBUF0: u8 = 0x99;
const SCON1: u8 = 0xC0;
const SBUF1: u8 = 0xC1;

/// Extended interrupt flag register (§4.9).
const EIF: u8 = 0x91;
/// EIF.INT2F–INT6F, bits 0–4, in vector order from INT2.
const EIF_FLAGS: [(Interrupt, u8); 5] = [
    (Interrupt::Int2, 1 << 0),
    (Interrupt::Int3, 1 << 1),
    (Interrupt::Int4, 1 << 2),
    (Interrupt::Int5, 1 << 3),
    (Interrupt::Int6, 1 << 4),
];
const EIF_INT2F: u8 = 1 << 0;
const EIF_INT4F: u8 = 1 << 2;
const EIF_INT5F: u8 = 1 << 3;
/// INT5F and INT6F are the EIF bits software can write; hardware clears the
/// others when the CPU vectors.
const EIF_WRITABLE: u8 = 0x18;

/// TCON.IE0 and TCON.IE1, the external interrupt flags.
const TCON_IE0: u8 = 1 << 1;
const TCON_IE1: u8 = 1 << 3;

/// A reset that restarts the CPU core (§4.2, §4.9).
///
/// The simulator uses the modeled CPU core-related registers in Table 9 as its
/// watchdog reset boundary. That includes the interrupt controls, WDCON (with
/// the exceptions in §4.9.3), P0–P3, Timers 0–2 and UART0/1. Figure 50 shows
/// software reset and reboot driving `system_rst_n`. The simulator also resets
/// CSREPR, the DMA and millisecond timer block, the DMA bus grant, the TOE, the
/// Ethernet MAC and the startup peripheral stubs on those resets.
///
/// The CPU keeps internal RAM and the board keeps xDATA, flash and modeled PHY
/// state. Reboot reloads the program SRAM mirror from flash. The image relies on
/// xDATA surviving a software reset. It sets `0x44D9` before CSREPR.SW_RST at
/// `0x04F121` and tests it at `0x03FFA8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reset {
    /// CSREPR.SW_RST.
    Software,
    /// CSREPR.SW_RBT: also reruns the boot loader's program mirroring (§4.6.1).
    /// The [`Machine`](crate::machine::Machine) applies it one instruction after
    /// the write.
    Reboot,
    /// A watchdog time-out with WDCON.EWT set (§4.9.3).
    Watchdog,
}

impl fmt::Display for Reset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Software => "software reset",
            Self::Reboot => "software reboot",
            Self::Watchdog => "watchdog reset",
        })
    }
}

/// The operating system clock that the SYSCK_SEL\[1:0\] pins select (§4.1), as
/// CSREPR.SCS reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemClock {
    /// SYSCK_SEL = 00.
    Mhz25,
    /// SYSCK_SEL = 01.
    Mhz50,
    /// SYSCK_SEL = 11.
    Mhz100,
}

impl SystemClock {
    /// The frequency in hertz.
    #[must_use]
    pub fn hz(self) -> u64 {
        match self {
            Self::Mhz25 => 25_000_000,
            Self::Mhz50 => 50_000_000,
            Self::Mhz100 => 100_000_000,
        }
    }

    /// CSREPR.SCS\[7:6\].
    fn scs(self) -> u8 {
        match self {
            Self::Mhz25 => 0b00 << 6,
            Self::Mhz50 => 0b01 << 6,
            Self::Mhz100 => 0b11 << 6,
        }
    }
}

const FARM_WINDOW: std::ops::Range<u32> = 0x4000..0x8000;

/// Ethernet PHY command register (§4.16.2).
const EPCR: u8 = 0xBE;
/// Ethernet PHY data register (§4.16.2).
const EPDR: u8 = 0xBF;

/// A bus access outside the modeled hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Fault {
    /// A code fetch or `MOVC` above on-chip flash, where only optional external
    /// flash could answer.
    UnmappedCode {
        /// Program address.
        address: u32,
    },
    /// A `MOVX` above on-chip xDATA, where only optional external SRAM could answer.
    UnmappedXdata {
        /// Data address.
        address: u32,
    },
    /// A `MOVX` program write above on-chip program memory.
    ProgramWrite {
        /// Program address.
        address: u32,
        /// Byte written.
        value: u8,
    },
    /// PCON requested STOP, power management mode, or both.
    UnsupportedPowerMode {
        /// The written PCON value.
        pcon: u8,
    },
    /// A peripheral operation the simulator does not model yet.
    Unmodeled {
        /// The kind of resource, such as "embedded PHY register".
        what: &'static str,
        /// Its address within that resource.
        address: u32,
    },
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnmappedCode { address } => {
                write!(f, "program read at unmapped address {address:#08x}")
            }
            Self::UnmappedXdata { address } => {
                write!(f, "xDATA access at unmapped address {address:#08x}")
            }
            Self::ProgramWrite { address, value } => {
                write!(f, "program write of {value:#04x} at {address:#08x}")
            }
            Self::UnsupportedPowerMode { pcon } => {
                write!(
                    f,
                    "unsupported STOP/PMM request in PCON (0x87), value {pcon:#04x}"
                )
            }
            Self::Unmodeled { what, address } => {
                write!(f, "unmodeled {what} {address:#04x}")
            }
        }
    }
}

/// Which SFRs the firmware has read or written, for finding unmodeled peripherals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SfrUse {
    read: u128,
    written: u128,
}

impl SfrUse {
    fn bit(address: u8) -> u128 {
        1 << (address & 0x7F)
    }

    /// SFR addresses read so far, in ascending order.
    pub fn read(&self) -> impl Iterator<Item = u8> + '_ {
        (0x80..=0xFF).filter(|&address| self.read & Self::bit(address) != 0)
    }

    /// SFR addresses written so far, in ascending order.
    pub fn written(&self) -> impl Iterator<Item = u8> + '_ {
        (0x80..=0xFF).filter(|&address| self.written & Self::bit(address) != 0)
    }
}

/// Memories and SFRs of the chip, implementing [`Bus`] for the CPU core.
pub struct Board {
    flash: Flash,
    program_sram: Box<[u8]>,
    xram: Box<[u8]>,
    sfr: [u8; 128],
    sfr_use: SfrUse,
    clock: SystemClock,
    csrepr: u8,
    timers: Timers,
    uart0: SerialPort,
    uart1: SerialPort,
    phy: Phy,
    mac: Mac,
    toe: Toe,
    /// MACAR as it reads when the image starts.
    mac_address: [u8; 6],
    ring_end: RingEnd,
    dma_timer: DmaTimer,
    /// DBAR.BUS_REQ as latched at the end of the last step.
    bus_request: bool,
    /// DBAR.BUS_GR.
    bus_granted: bool,
    /// The INT2 and INT4 request lines as of the last step.
    int2_line: bool,
    int4_line: bool,
    watchdog: Watchdog,
    eif: u8,
    reset: Option<Reset>,
    fault: Option<Fault>,
}

impl fmt::Debug for Board {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Board")
            .field("clock", &self.clock)
            .field("csrepr", &format_args!("{:#04x}", self.csrepr()))
            .field("fault", &self.fault)
            .finish_non_exhaustive()
    }
}

impl Board {
    /// Creates a board whose flash holds `flash` and whose SYSCK_SEL pins select
    /// `clock`, then runs the hardware boot loader.
    ///
    /// # Panics
    ///
    /// Panics if `flash` is not exactly [`FLASH_SIZE`](crate::image::FLASH_SIZE)
    /// bytes.
    #[must_use]
    pub fn new(flash: Box<[u8]>, clock: SystemClock) -> Self {
        let mut board = Self {
            flash: Flash::new(flash),
            program_sram: vec![0; PROGRAM_SRAM_SIZE].into_boxed_slice(),
            xram: vec![0; XRAM_SIZE].into_boxed_slice(),
            sfr: Self::reset_sfr_latches(),
            sfr_use: SfrUse::default(),
            clock,
            csrepr: 0,
            timers: Timers::new(),
            uart0: SerialPort::new(Port::Uart0),
            uart1: SerialPort::new(Port::Uart1),
            phy: Phy::new(),
            mac: Mac::new(),
            toe: Toe::new(),
            mac_address: [0; 6],
            ring_end: RingEnd::default(),
            dma_timer: DmaTimer::new(),
            bus_request: false,
            bus_granted: false,
            int2_line: false,
            int4_line: false,
            watchdog: Watchdog::new(),
            eif: 0,
            reset: None,
            fault: None,
        };
        board.boot_load();
        board
    }

    /// Copies the lowest 16 KB of flash into program SRAM, as the hardware boot
    /// loader does after power-on and software reboot (§4.6.1).
    pub fn boot_load(&mut self) {
        self.program_sram
            .copy_from_slice(&self.flash.contents()[..PROGRAM_SRAM_SIZE]);
    }

    /// The on-chip flash contents.
    #[must_use]
    pub fn flash(&self) -> &[u8] {
        self.flash.contents()
    }

    /// Reports whether software programmed or erased flash since the last call.
    pub fn take_flash_modified(&mut self) -> bool {
        self.flash.take_modified()
    }

    /// The on-chip xDATA SRAM.
    #[must_use]
    pub fn xram(&self) -> &[u8] {
        &self.xram
    }

    /// Mutable access to the on-chip xDATA SRAM.
    pub fn xram_mut(&mut self) -> &mut [u8] {
        &mut self.xram
    }

    /// The SFRs the firmware has used so far.
    #[must_use]
    pub fn sfr_use(&self) -> SfrUse {
        self.sfr_use
    }

    /// The system clock the board runs at.
    #[must_use]
    pub fn clock(&self) -> SystemClock {
        self.clock
    }

    /// UART0, the console port.
    pub fn uart0_mut(&mut self) -> &mut SerialPort {
        &mut self.uart0
    }

    /// UART1.
    pub fn uart1_mut(&mut self) -> &mut SerialPort {
        &mut self.uart1
    }

    /// Advances the timers, UARTs, watchdog and MAC link monitor by `clocks`
    /// system clocks, then latches DMA and INT4 requests.
    ///
    /// `ckcon` and `pcon` are the core's CKCON and PCON, which select timer
    /// dividers and UART baud doubling. Unsupported power modes record a fault.
    pub fn tick(&mut self, clocks: u64, ckcon: u8, pcon: u8) {
        if pcon & (PCON_STOP | PCON_PMM) != 0 {
            self.record(Fault::UnsupportedPowerMode { pcon });
            return;
        }
        let overflows = match self.timers.tick(clocks, ckcon) {
            Ok(overflows) => overflows,
            Err(fault) => {
                self.record(fault);
                return;
            }
        };
        let transmit = self.timers.uart0_transmit_source();
        let receive = self.timers.uart0_receive_source();
        self.uart0.tick(clocks, overflows, pcon, transmit, receive);
        self.uart1.tick(
            clocks,
            overflows,
            pcon,
            BaudSource::Timer1,
            BaudSource::Timer1,
        );
        if self.dma_timer.tick(clocks, self.clock) {
            self.eif |= EIF_INT5F;
        }
        // A watchdog reset applies when this step ends, so it replaces a software
        // reboot requested in the same step, which would apply one instruction later.
        if self.watchdog.tick(clocks, ckcon) && self.reset != Some(Reset::Software) {
            self.reset = Some(Reset::Watchdog);
        }
        let link = self.phy.link_up();
        self.mac.tick(clocks, self.clock, link);
        self.bus_request = self.dma_timer.dma_requested() || self.toe.dma_requested(&self.mac);
        if self.bus_request && self.bus_granted {
            self.run_dma();
        }
        let int2 = self.bus_request && !self.bus_granted;
        if int2 && !self.int2_line {
            self.eif |= EIF_INT2F;
        }
        self.int2_line = int2;
        let int4 = self.peripheral_interrupts() != 0;
        if int4 && !self.int4_line {
            self.eif |= EIF_INT4F;
        }
        self.int4_line = int4;
    }

    /// PISS1R: the INT4 sources with a pending interrupt.
    fn peripheral_interrupts(&self) -> u8 {
        let mut pending = 0;
        if self.mac.interrupt_pending() {
            pending |= PISS1R_ETH_INT;
        }
        if self.toe.interrupt_pending() {
            pending |= PISS1R_TOE_INT;
        }
        pending
    }

    /// Runs every pending DMA transfer under the bus grant, then ends the grant.
    fn run_dma(&mut self) {
        if self.dma_timer.dma_requested() {
            match self.dma_timer.transfer(&mut self.xram, &self.toe) {
                Ok(true) => self.eif |= EIF_INT5F,
                Ok(false) => {}
                Err(fault) => self.record(fault),
            }
        }
        let link = self.phy.link_up();
        if let Err(fault) = self.toe.transfer(&mut self.xram, &mut self.mac, link) {
            self.record(fault);
        }
        self.bus_request = false;
        self.bus_granted = false;
    }

    /// Offers the MAC a frame from the wire, without its CRC.
    pub fn receive_frame(&mut self, frame: &[u8]) -> Delivery {
        let link = self.phy.link_up();
        self.mac.receive(frame, link)
    }

    /// Removes and returns the frames the MAC sent to the wire since the last call.
    pub fn take_transmitted_frames(&mut self) -> Vec<Vec<u8>> {
        self.mac.take_transmitted()
    }

    /// The MAC address in the MAC's MACAR register.
    #[must_use]
    pub fn mac_address(&self) -> [u8; 6] {
        self.mac.address()
    }

    /// Removes and returns a reset that software or the watchdog requested, which
    /// the [`Machine`](crate::machine::Machine) applies with [`Board::reset`].
    pub fn take_reset(&mut self) -> Option<Reset> {
        self.reset.take()
    }

    /// Resets the watchdog, Timers 0–2, UART0/1, EIF and the P0–P3 latches.
    /// Software reset and reboot also reset CSREPR, the DMA and millisecond timer
    /// block, the bus grant, the TOE, the MAC and the other startup stubs.
    /// The board keeps xDATA, flash, modeled PHY state and the host-side UART
    /// queues across every reset. Reboot reloads program SRAM from flash.
    /// A reset request not yet taken is dropped: this reset replaces it.
    pub fn reset(&mut self, kind: Reset) {
        self.reset = None;
        self.watchdog.reset(kind == Reset::Watchdog);
        self.timers = Timers::new();
        self.uart0.reset();
        self.uart1.reset();
        self.eif = 0;
        // EIF restarts empty, so a request line still high raises it again.
        self.int2_line = false;
        self.int4_line = false;
        for port in PORTS {
            self.sfr[usize::from(port & 0x7F)] = PORT_RESET;
        }
        if kind == Reset::Watchdog {
            return;
        }

        self.dma_timer = DmaTimer::new();
        self.toe = Toe::new();
        self.toe.set_ring_end(self.ring_end);
        self.mac = Mac::new();
        self.mac.set_address(self.mac_address);
        self.phy.hold_in_reset(!self.mac.phy_running());
        self.bus_request = false;
        self.bus_granted = false;
        self.csrepr = 0;
        self.sfr = Self::reset_sfr_latches();
        if kind == Reset::Reboot {
            self.boot_load();
        }
    }

    /// Sets the MAC address that MACAR holds after power-on and every reset
    /// of the MAC. On a real module the configuration EEPROM's Node ID or the
    /// vendor boot loader puts it there before the image starts; the simulator
    /// leaves it 0 unless told otherwise.
    pub fn set_mac_address(&mut self, address: [u8; 6]) {
        self.mac_address = address;
        self.mac.set_address(address);
    }

    /// Selects what the TOE does with a received packet that does not fit before
    /// the end of its ring while TL4CR.ERCB is clear, now and after every reset.
    pub fn set_receive_ring_end(&mut self, ring_end: RingEnd) {
        self.ring_end = ring_end;
        self.toe.set_ring_end(ring_end);
    }

    /// The embedded Ethernet PHY.
    #[must_use]
    pub fn phy(&self) -> &Phy {
        &self.phy
    }

    /// Removes and returns the first fault since the last call.
    pub fn take_fault(&mut self) -> Option<Fault> {
        self.fault.take()
    }

    fn record(&mut self, fault: Fault) {
        self.fault.get_or_insert(fault);
    }

    /// The startup SFR latches as reset leaves them.
    fn reset_sfr_latches() -> [u8; 128] {
        let mut latches = [0; 128];
        for port in PORTS {
            latches[usize::from(port & 0x7F)] = PORT_RESET;
        }
        latches
    }

    fn sfr_value(&self, address: u8) -> u8 {
        self.sfr[usize::from(address & 0x7F)]
    }

    /// Reads program memory as the CPU would, without side effects; `None` above
    /// on-chip flash.
    #[must_use]
    pub fn peek_code(&self, address: u32) -> Option<u8> {
        let index = usize::try_from(address).ok()?;
        if index < PROGRAM_SRAM_SIZE {
            return Some(self.program_sram[index]);
        }
        self.flash.read(self.flash_address(address))
    }

    /// The flash address that a program address at or above program SRAM selects.
    fn flash_address(&self, address: u32) -> u32 {
        if self.farm() && FARM_WINDOW.contains(&address) {
            address - FARM_WINDOW.start
        } else {
            address
        }
    }

    fn farm(&self) -> bool {
        self.csrepr & CSREPR_FARM != 0
    }

    /// CSREPR with its read-only pin bits; PMS (bit 4) reads 0 because the
    /// ObserverIP has no memory outside the chip (`docs/DEVICE.md`).
    fn csrepr(&self) -> u8 {
        self.clock.scs() | CSREPR_ICD | self.csrepr
    }
}

impl Bus for Board {
    fn code_read(&mut self, address: u32) -> u8 {
        self.peek_code(address).unwrap_or_else(|| {
            self.record(Fault::UnmappedCode { address });
            ERASED
        })
    }

    fn code_write(&mut self, address: u32, value: u8) {
        if let Ok(index) = usize::try_from(address)
            && let Some(byte) = self.program_sram.get_mut(index)
        {
            *byte = value;
            return;
        }
        if let Err(fault) = self.flash.write(self.flash_address(address), value) {
            self.record(fault);
        }
    }

    fn xdata_read(&mut self, address: u32) -> u8 {
        let index = usize::try_from(address).unwrap_or(usize::MAX);
        if let Some(&byte) = self.xram.get(index) {
            byte
        } else {
            self.record(Fault::UnmappedXdata { address });
            ERASED
        }
    }

    fn xdata_write(&mut self, address: u32, value: u8) {
        let index = usize::try_from(address).unwrap_or(usize::MAX);
        if let Some(byte) = self.xram.get_mut(index) {
            *byte = value;
        } else {
            self.record(Fault::UnmappedXdata { address });
        }
    }

    fn sfr_read(&mut self, address: u8, _kind: SfrRead) -> u8 {
        self.sfr_use.read |= SfrUse::bit(address);
        if let Some(value) = self.timers.read(address) {
            return value;
        }
        match address {
            CSREPR => self.csrepr(),
            SCON0 => self.uart0.scon(),
            SBUF0 => self.uart0.sbuf(),
            SCON1 => self.uart1.scon(),
            SBUF1 => self.uart1.sbuf(),
            EPCR => self.phy.read_command(),
            EPDR => self.phy.read_data(),
            EIF => self.eif,
            watchdog::WDCON => self.watchdog.wdcon(),
            dma_timer::DDR => self.dma_timer.read_data(),
            dma_timer::SDSTSR => self.dma_timer.read_status(),
            dma_timer::DCIR => {
                self.record(Fault::Unmodeled {
                    what: "read of write-only DCIR",
                    address: u32::from(address),
                });
                0
            }
            toe::TDR => self.toe.read_data(),
            mac::MDR => self.mac.read_data(),
            DBAR => {
                let mut dbar = 0;
                if self.bus_granted {
                    dbar |= DBAR_BUS_GR;
                }
                if self.bus_request {
                    dbar |= DBAR_BUS_REQ;
                }
                dbar
            }
            PISS1R => self.peripheral_interrupts(),
            // UART2, the only PISS2R source, is not modeled and never interrupts.
            PISS2R => 0,
            P0 | P1 | sfr::P2 | P3 | I2CDR => self.sfr_value(address),
            _ => {
                self.record(Fault::Unmodeled {
                    what: "SFR read",
                    address: u32::from(address),
                });
                0
            }
        }
    }

    fn sfr_write(&mut self, address: u8, value: u8, access: SfrWrite) {
        self.sfr_use.written |= SfrUse::bit(address);
        if self.timers.write(address, value) {
            return;
        }
        match address {
            CSREPR => {
                if value & CSREPR_SW_RBT != 0 {
                    self.reset.get_or_insert(Reset::Reboot);
                } else if value & CSREPR_SW_RST != 0 {
                    self.reset.get_or_insert(Reset::Software);
                }
                self.csrepr = value & CSREPR_WRITABLE;
            }
            watchdog::WDCON => self.watchdog.set_wdcon(value, access),
            SCON0 => self.uart0.set_scon(value),
            SBUF0 => self.uart0.set_sbuf(value),
            SCON1 => self.uart1.set_scon(value),
            SBUF1 => self.uart1.set_sbuf(value),
            EPCR => {
                if let Err(fault) = self.phy.write_command(value) {
                    self.record(fault);
                }
            }
            EPDR => self.phy.write_data(value),
            EIF => self.eif = (self.eif & !EIF_WRITABLE) | (value & EIF_WRITABLE),
            dma_timer::DDR => self.dma_timer.write_data(value),
            dma_timer::DCIR => {
                if let Err(fault) = self.dma_timer.write_command(value) {
                    self.record(fault);
                }
            }
            dma_timer::SDSTSR => self.record(Fault::Unmodeled {
                what: "write to clear-on-read SDSTSR",
                address: u32::from(address),
            }),
            toe::TCIR => {
                if let Err(fault) = self.toe.write_command(value) {
                    self.record(fault);
                }
            }
            toe::TDR => self.toe.write_data(value),
            mac::MCIR => {
                if let Err(fault) = self.mac.write_command(value) {
                    self.record(fault);
                }
                // PCR.IPRL holds the embedded PHY in reset (p.211).
                self.phy.hold_in_reset(!self.mac.phy_running());
            }
            mac::MDR => self.mac.write_data(value),
            P0 | P1 | sfr::P2 | P3 | I2CCIR | I2CDR => {
                self.sfr[usize::from(address & 0x7F)] = value;
            }
            DBAR if value & DBAR_BUS_GR != 0 => {
                self.bus_granted = true;
                if self.bus_request {
                    self.run_dma();
                }
            }
            DBAR => {}
            _ => self.record(Fault::Unmodeled {
                what: "SFR write",
                address: u32::from(address),
            }),
        }
    }

    fn interrupt_requests(&mut self) -> InterruptSet {
        let tcon = self.timers.tcon();
        let mut requests = InterruptSet::EMPTY;
        let sources = [
            (Interrupt::Int0, tcon & TCON_IE0 != 0),
            (Interrupt::Timer0, self.timers.timer0_flag()),
            (Interrupt::Int1, tcon & TCON_IE1 != 0),
            (Interrupt::Timer1, self.timers.timer1_flag()),
            (Interrupt::Uart0, self.uart0.interrupt_pending()),
            (Interrupt::Timer2, self.timers.timer2_flag()),
            (Interrupt::Uart1, self.uart1.interrupt_pending()),
        ];
        for (source, pending) in sources {
            if pending {
                requests.insert(source);
            }
        }
        for (source, flag) in EIF_FLAGS {
            if self.eif & flag != 0 {
                requests.insert(source);
            }
        }
        if self.watchdog.interrupt_pending() {
            requests.insert(Interrupt::Watchdog);
        }
        requests
    }

    /// Clears the flags that Table 18 says hardware clears on vectoring.
    fn interrupt_taken(&mut self, source: Interrupt) {
        match source {
            Interrupt::Int0 => self.timers.set_tcon(self.timers.tcon() & !TCON_IE0),
            Interrupt::Timer0 => self.timers.acknowledge_timer0(),
            Interrupt::Int1 => self.timers.set_tcon(self.timers.tcon() & !TCON_IE1),
            Interrupt::Timer1 => self.timers.acknowledge_timer1(),
            Interrupt::Int2 | Interrupt::Int3 | Interrupt::Int4 => {
                let flag = EIF_FLAGS
                    .iter()
                    .find(|&&(flagged, _)| flagged == source)
                    .map_or(0, |&(_, flag)| flag);
                self.eif &= !flag;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board() -> Board {
        let mut flash = vec![ERASED; crate::image::FLASH_SIZE].into_boxed_slice();
        flash[0x0010] = 0x10;
        flash[0x4010] = 0x40;
        flash[0x7_FFFF] = 0x7F;
        Board::new(flash, SystemClock::Mhz100)
    }

    #[test]
    fn program_sram_mirrors_the_boot_sector_at_load_time() {
        let mut board = board();
        // Program flash 0x0010 to 0x00 through the FARM window (§4.6.4, case 2).
        board.sfr_write(CSREPR, CSREPR_FARM, SfrWrite::Normal);
        for (address, value) in [
            (0x4555, 0xAA),
            (0x42AA, 0x55),
            (0x4555, 0xA0),
            (0x4010, 0x00),
        ] {
            board.code_write(address, value);
        }
        board.sfr_write(CSREPR, 0, SfrWrite::Normal);
        assert_eq!(board.take_fault(), None);
        assert!(board.take_flash_modified());
        assert_eq!(board.flash()[0x0010], 0x00);
        assert_eq!(
            board.code_read(0x0010),
            0x10,
            "fetches come from program SRAM"
        );
        board.boot_load();
        assert_eq!(board.code_read(0x0010), 0x00);
    }

    #[test]
    fn only_a_reboot_reloads_program_sram() {
        let mut board = board();
        board.sfr_write(CSREPR, CSREPR_FARM, SfrWrite::Normal);
        for (address, value) in [
            (0x4555, 0xAA),
            (0x42AA, 0x55),
            (0x4555, 0xA0),
            (0x4010, 0x00),
        ] {
            board.code_write(address, value);
        }
        board.xram_mut()[0x44D9] = 0x01;
        board.sfr_write(CSREPR, CSREPR_SW_RST, SfrWrite::Normal);
        let kind = board.take_reset().expect("SW_RST requests a reset");
        assert_eq!(kind, Reset::Software);
        board.reset(kind);
        assert_eq!(board.code_read(0x0010), 0x10, "program SRAM kept");
        assert_eq!(board.csrepr() & CSREPR_FARM, 0, "FARM cleared");
        assert_eq!(board.xram()[0x44D9], 0x01, "xDATA kept");

        board.sfr_write(CSREPR, CSREPR_SW_RBT, SfrWrite::Normal);
        let kind = board.take_reset().expect("SW_RBT requests a reset");
        assert_eq!(kind, Reset::Reboot);
        board.reset(kind);
        assert_eq!(board.code_read(0x0010), 0x00, "program SRAM reloaded");
        assert_eq!(board.xram()[0x44D9], 0x01, "xDATA kept");
    }

    #[test]
    fn program_sram_writes_are_distinct_from_the_flash_mirror() {
        let mut board = board();
        board.sfr_write(CSREPR, CSREPR_FARM, SfrWrite::Normal);
        board.code_write(0x0010, 0x42);
        assert_eq!(board.take_fault(), None);
        assert_eq!(board.code_read(0x0010), 0x42);
        assert_eq!(board.code_read(0x4010), 0x10, "FARM still reads flash");
        assert!(!board.take_flash_modified());

        board.reset(Reset::Software);
        assert_eq!(board.code_read(0x0010), 0x42);
        board.reset(Reset::Reboot);
        assert_eq!(board.code_read(0x0010), 0x10);
    }

    #[test]
    fn port_latches_reset_high() {
        let mut board = board();
        for port in PORTS {
            assert_eq!(board.sfr_read(port, SfrRead::Value), 0xFF, "{port:#04x}");
            assert_eq!(board.sfr_read(port, SfrRead::Latch), 0xFF, "{port:#04x}");
        }
        for kind in [Reset::Software, Reset::Reboot, Reset::Watchdog] {
            for port in PORTS {
                board.sfr_write(port, 0x00, SfrWrite::Normal);
            }
            board.reset(kind);
            for port in PORTS {
                assert_eq!(board.sfr_read(port, SfrRead::Value), 0xFF, "{kind}");
            }
        }
        assert_eq!(board.take_fault(), None);
    }

    /// Reads MSTR through DCIR and DDR, LSB first.
    fn mstr(board: &mut Board) -> [u8; 2] {
        board.sfr_write(dma_timer::DCIR, 0x0C, SfrWrite::Normal);
        [
            board.sfr_read(dma_timer::DDR, SfrRead::Value),
            board.sfr_read(dma_timer::DDR, SfrRead::Value),
        ]
    }

    /// Exercises the simulator's split between core-related registers and the
    /// peripheral state that survives a watchdog reset.
    #[test]
    fn only_system_resets_clear_the_peripheral_logic() {
        use crate::periph::timers::sfr::{T2CON, TCON, TMOD};
        const TCON_TR0_TF0: u8 = 0x30;
        const T2CON_TF2: u8 = 0x80;
        const SCON_TI: u8 = 0x02;
        /// MSTR = 0x900A: INT5 every 10 ms, as the image programs it.
        const MSTR_10_MS: [u8; 2] = [0x0A, 0x90];
        const TEN_MS: u64 = 1_000_000;
        const ELAPSED_IN_NEXT_PERIOD: u64 = 350_000;
        const REMAINING: u64 = TEN_MS - ELAPSED_IN_NEXT_PERIOD;
        const TL4DGR: u8 = 0x24;

        for kind in [Reset::Software, Reset::Reboot, Reset::Watchdog] {
            let mut board = board();
            board.sfr_write(TMOD, 0x01, SfrWrite::Normal);
            board.sfr_write(TCON, TCON_TR0_TF0, SfrWrite::Normal);
            board.sfr_write(T2CON, T2CON_TF2, SfrWrite::Normal);
            board.sfr_write(SCON0, SCON_TI, SfrWrite::Normal);
            board.sfr_write(SCON1, SCON_TI, SfrWrite::Normal);
            board.sfr_write(CSREPR, CSREPR_FARM, SfrWrite::Normal);
            board.sfr_write(DBAR, DBAR_BUS_GR, SfrWrite::Normal);
            board.sfr_write(toe::TDR, 0x42, SfrWrite::Normal);
            board.sfr_write(toe::TCIR, TL4DGR, SfrWrite::Normal);
            for byte in MSTR_10_MS {
                board.sfr_write(dma_timer::DDR, byte, SfrWrite::Normal);
            }
            board.sfr_write(dma_timer::DCIR, 0x0C, SfrWrite::Normal);
            board.tick(TEN_MS + ELAPSED_IN_NEXT_PERIOD, 0x07, 0);
            // The elapsed clocks also set WDIF with watchdog resets disabled.
            board.sfr_write(watchdog::WDCON, 0, SfrWrite::Timed);
            assert_eq!(
                board.interrupt_requests(),
                InterruptSet::EMPTY
                    .with(Interrupt::Timer0)
                    .with(Interrupt::Timer2)
                    .with(Interrupt::Uart0)
                    .with(Interrupt::Uart1)
                    .with(Interrupt::Int5),
                "{kind}: requests before the reset"
            );

            board.reset(kind);

            assert_eq!(board.interrupt_requests(), InterruptSet::EMPTY, "{kind}");
            for address in [TMOD, TCON, T2CON, SCON0, SCON1, EIF] {
                assert_eq!(board.sfr_read(address, SfrRead::Value), 0, "{kind}");
            }
            let system = kind != Reset::Watchdog;
            assert_eq!(board.farm(), !system, "{kind}: FARM");
            assert_eq!(
                board.sfr_read(DBAR, SfrRead::Value),
                if system { 0 } else { DBAR_BUS_GR },
                "{kind}: DBAR"
            );
            board.sfr_write(toe::TCIR, TL4DGR, SfrWrite::Normal);
            assert_eq!(
                board.sfr_read(toe::TDR, SfrRead::Value),
                if system { 0 } else { 0x42 },
                "{kind}: TOE register"
            );
            assert_eq!(
                mstr(&mut board),
                if system { [0x01, 0x00] } else { MSTR_10_MS },
                "{kind}: MSTR"
            );
            assert_eq!(
                board.sfr_read(dma_timer::SDSTSR, SfrRead::Value),
                if system { 0 } else { dma_timer::SDSTSR_STT },
                "{kind}: timer status"
            );
            board.tick(REMAINING - 1, 0x07, 0);
            assert_eq!(
                board.sfr_read(EIF, SfrRead::Value) & EIF_INT5F,
                0,
                "{kind}: no early timer interrupt"
            );
            board.tick(1, 0x07, 0);
            assert_eq!(
                board.sfr_read(EIF, SfrRead::Value) & EIF_INT5F != 0,
                !system,
                "{kind}: the millisecond timer keeps running"
            );
            assert_eq!(board.take_fault(), None, "{kind}");
        }
    }

    /// Writes `bytes` to a DMA and millisecond timer register.
    fn write_dma_register(board: &mut Board, index: u8, bytes: &[u8]) {
        for &byte in bytes {
            board.sfr_write(dma_timer::DDR, byte, SfrWrite::Normal);
        }
        board.sfr_write(dma_timer::DCIR, index, SfrWrite::Normal);
    }

    #[test]
    fn dma_waits_for_the_bus_grant_that_int2_asks_for() {
        const SDSSAR: u8 = 0x02;
        const SDTSAR: u8 = 0x06;
        const SDBCR: u8 = 0x0A;
        const SDCSR: u8 = 0x00;
        /// SDCSR.EI_SDC | SDCSR.GO.
        const START_WITH_INTERRUPT: u8 = 0x81;
        let mut board = board();
        board.xram_mut()[0x1000..0x1004].copy_from_slice(b"page");
        write_dma_register(&mut board, SDSSAR, &[0x00, 0x10, 0x00]);
        write_dma_register(&mut board, SDTSAR, &[0x00, 0x20, 0x00]);
        write_dma_register(&mut board, SDBCR, &[4, 0]);
        write_dma_register(&mut board, SDCSR, &[START_WITH_INTERRUPT]);
        board.tick(1, 0x07, 0);
        assert_eq!(board.sfr_read(EIF, SfrRead::Value), EIF_INT2F);
        assert_eq!(board.sfr_read(DBAR, SfrRead::Value), DBAR_BUS_REQ);
        assert_eq!(&board.xram()[0x2000..0x2004], &[0; 4], "not granted yet");

        board.interrupt_taken(Interrupt::Int2);
        board.tick(1, 0x07, 0);
        assert_eq!(
            board.sfr_read(EIF, SfrRead::Value),
            0,
            "INT2 is edge-triggered: the held request does not raise it again"
        );
        board.sfr_write(DBAR, DBAR_BUS_GR, SfrWrite::Normal);
        assert_eq!(&board.xram()[0x2000..0x2004], b"page");
        assert_eq!(board.sfr_read(DBAR, SfrRead::Value), 0, "grant ends");
        assert_eq!(board.sfr_read(EIF, SfrRead::Value), EIF_INT5F, "SDC");

        // A grant with no request waits for the next one.
        board.sfr_write(DBAR, DBAR_BUS_GR, SfrWrite::Normal);
        assert_eq!(board.sfr_read(DBAR, SfrRead::Value), DBAR_BUS_GR);
        write_dma_register(&mut board, SDTSAR, &[0x00, 0x30, 0x00]);
        write_dma_register(&mut board, SDCSR, &[START_WITH_INTERRUPT]);
        board.sfr_write(EIF, 0, SfrWrite::Normal);
        board.tick(1, 0x07, 0);
        assert_eq!(&board.xram()[0x3000..0x3004], b"page");
        assert_eq!(board.sfr_read(EIF, SfrRead::Value) & EIF_INT2F, 0);
        assert_eq!(board.take_fault(), None);
    }

    #[test]
    fn link_changes_reach_int4_through_piss1r() {
        const PLCIE: u8 = 0x26;
        const WPLS: u8 = 0x28;
        let mut board = board();
        board.sfr_write(mac::MDR, 0x01, SfrWrite::Normal);
        board.sfr_write(mac::MCIR, PLCIE, SfrWrite::Normal);
        assert_eq!(board.sfr_read(PISS1R, SfrRead::Value), 0);
        // The MAC samples the PHY's link every 200 ms (p.206).
        board.tick(SystemClock::Mhz100.hz() / 5, 0x07, 0);
        assert_eq!(board.sfr_read(PISS1R, SfrRead::Value), PISS1R_ETH_INT);
        assert_eq!(board.sfr_read(PISS2R, SfrRead::Value), 0);
        assert_eq!(board.sfr_read(EIF, SfrRead::Value) & EIF_INT4F, EIF_INT4F);
        assert!(board.interrupt_requests().contains(Interrupt::Int4));

        board.sfr_write(mac::MCIR, WPLS, SfrWrite::Normal);
        assert_eq!(
            board.sfr_read(mac::MDR, SfrRead::Value) & 0x03,
            0x03,
            "link up, and changed"
        );
        assert_eq!(board.sfr_read(PISS1R, SfrRead::Value), 0, "read clears it");
        assert_eq!(board.take_fault(), None);
    }

    #[test]
    fn pcr_holds_the_embedded_phy_in_reset() {
        const RCR: u8 = 0x0A;
        const MSMR: u8 = 0x20;
        const PCR: u8 = 0x22;
        /// RCR.SO | RCR.AC | RCR.AB, as the image starts the MAC.
        const RCR_STARTED: u8 = 0xC8;
        /// MSMR's reset value with RE set.
        const MSMR_RECEIVING: u8 = 0xF4;
        let broadcast = [0xFF; 60];
        let mut board = board();
        for (index, value) in [(RCR, RCR_STARTED), (MSMR, MSMR_RECEIVING)] {
            board.sfr_write(mac::MDR, value, SfrWrite::Normal);
            board.sfr_write(mac::MCIR, index, SfrWrite::Normal);
        }
        assert_eq!(board.receive_frame(&broadcast), Delivery::Accepted);
        for (pcr, delivery) in [(0x03, Delivery::Dropped), (0x07, Delivery::Accepted)] {
            board.sfr_write(mac::MDR, pcr, SfrWrite::Normal);
            board.sfr_write(mac::MCIR, PCR, SfrWrite::Normal);
            assert_eq!(board.receive_frame(&broadcast), delivery, "PCR {pcr:#04x}");
            assert_eq!(
                board.phy().link_up(),
                delivery == Delivery::Accepted,
                "PCR {pcr:#04x}: the link follows IPRL"
            );
        }
        assert_eq!(board.take_fault(), None);
    }

    #[test]
    fn network_settings_outlast_every_reset() {
        const MACAR: u8 = 0x10;
        let address = [0x02, 0x11, 0x22, 0x33, 0x44, 0x55];
        let mut board = board();
        board.set_mac_address(address);
        board.set_receive_ring_end(RingEnd::Drop);
        for kind in [Reset::Software, Reset::Reboot, Reset::Watchdog] {
            board.reset(kind);
            board.sfr_write(mac::MCIR, MACAR, SfrWrite::Normal);
            let macar: Vec<u8> = (0..6)
                .map(|_| board.sfr_read(mac::MDR, SfrRead::Value))
                .collect();
            // MDR reads NODE_ADDR 0, the last octet on the wire, first.
            assert_eq!(macar, [0x55, 0x44, 0x33, 0x22, 0x11, 0x02], "after {kind}");
            assert_eq!(board.mac_address(), address, "after {kind}");
            assert_eq!(board.toe.ring_end(), RingEnd::Drop, "after {kind}");
        }
        assert_eq!(board.take_fault(), None);
    }

    #[test]
    fn only_named_startup_stubs_accept_unmodeled_register_access() {
        let mut board = board();
        board.sfr_write(I2CCIR, 1, SfrWrite::Normal);
        board.sfr_write(I2CDR, 0x42, SfrWrite::Normal);
        assert_eq!(board.sfr_read(I2CDR, SfrRead::Value), 0x42);
        // BUS_REQ is read-only, and nothing requests the bus.
        board.sfr_write(DBAR, DBAR_BUS_GR | DBAR_BUS_REQ, SfrWrite::Normal);
        assert_eq!(board.sfr_read(DBAR, SfrRead::Value), DBAR_BUS_GR);
        assert_eq!(board.take_fault(), None);

        // CCAP0L belongs to the unmodeled PCA and has no startup stub.
        let pca = 0xB1;
        board.sfr_write(pca, 0x42, SfrWrite::Normal);
        assert_eq!(
            board.take_fault(),
            Some(Fault::Unmodeled {
                what: "SFR write",
                address: u32::from(pca),
            })
        );
        let _ = board.sfr_read(pca, SfrRead::Value);
        assert_eq!(
            board.take_fault(),
            Some(Fault::Unmodeled {
                what: "SFR read",
                address: u32::from(pca),
            })
        );
    }

    #[test]
    fn farm_remaps_the_second_16_kb_to_the_boot_sector() {
        let mut board = board();
        assert_eq!(board.code_read(0x4010), 0x40);
        board.sfr_write(CSREPR, CSREPR_FARM, SfrWrite::Normal);
        assert_eq!(board.code_read(0x4010), 0x10);
        assert_eq!(board.code_read(0x0010), 0x10, "program SRAM is unaffected");
        assert_eq!(
            board.code_read(0x7_FFFF),
            0x7F,
            "flash above 32 KB is unaffected"
        );
    }

    #[test]
    fn accesses_outside_on_chip_memory_fault() {
        let mut board = board();
        assert_eq!(board.code_read(0x08_0000), ERASED);
        assert_eq!(
            board.take_fault(),
            Some(Fault::UnmappedCode { address: 0x08_0000 })
        );
        board.xdata_write(0x7FFF, 1);
        assert_eq!(board.take_fault(), None);
        board.xdata_write(0x8000, 1);
        assert_eq!(
            board.take_fault(),
            Some(Fault::UnmappedXdata { address: 0x8000 })
        );
    }

    #[test]
    fn sfr_use_lists_touched_registers() {
        let mut board = board();
        board.sfr_read(0x99, SfrRead::Value);
        board.sfr_write(0x8F, 0, SfrWrite::Normal);
        board.sfr_write(0xEB, 0, SfrWrite::Normal);
        let used = board.sfr_use();
        assert_eq!(used.read().collect::<Vec<_>>(), [0x99]);
        assert_eq!(used.written().collect::<Vec<_>>(), [0x8F, 0xEB]);
    }
}

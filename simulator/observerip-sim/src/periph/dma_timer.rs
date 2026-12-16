//! The software DMA and millisecond timer register block (datasheet §4.7.3,
//! §4.11.4).
//!
//! Software reaches the registers of Table 17 indirectly: it writes a register's
//! bytes to DDR, LSB first, and then the register's index to DCIR. To read a
//! register, it writes the index to DCIR and then reads DDR, LSB first. SDSTSR
//! reports completion: STT when the millisecond timer reaches its timeout and SDC
//! when a software DMA transfer ends. Both bits clear when read. Either event raises
//! INT5 when its enable bit is set.
//!
//! The millisecond timer counts 1 ms pulses, which come from dividing the system
//! clock by 25,000, 50,000 or 100,000 for SYSCK_SEL 25, 50 or 100 MHz (Table 27).
//! When the count reaches MS_TMR, the timer restarts from 0.
//!
//! Software DMA (§4.7.3) copies a block of xDATA. Setting SDCSR.GO requests the
//! xDATA bus like the TOE does; once software grants it, the
//! [`Board`](crate::board::Board) runs [`DmaTimer::transfer`]. With SDCSR.SAIR the
//! source follows the receive packet buffer ring, and with TAIT the target follows
//! the transmit ring, wrapping from the ring's last page to its first. The
//! datasheet lists the requests that end in DMAERR but not how such a transfer
//! completes, so they stop the run. Its overlap rule names linear address ranges;
//! for a ring-aware transfer the model applies it to the bytes the transfer
//! actually reads and writes, so a copy never overwrites its own unread source.

use std::ops::Range;

use crate::board::Fault;
use crate::board::SystemClock;
use crate::periph::toe::{Ring, Toe};

/// DMA command index register.
pub const DCIR: u8 = 0x9B;
/// DMA data register.
pub const DDR: u8 = 0x9C;
/// Software DMA and millisecond timer status register.
pub const SDSTSR: u8 = 0x94;

/// SDSTSR.SDC: a software DMA transfer completed.
pub const SDSTSR_SDC: u8 = 1 << 0;
/// SDSTSR.STT: the millisecond timer reached its timeout.
pub const SDSTSR_STT: u8 = 1 << 1;

/// DCIR value that aborts a command.
const ABORT: u8 = 0xFF;

/// The registers of Table 17, by index and width in bytes.
const REGISTERS: [(u8, usize); 5] = [(SDCSR, 1), (SDSSAR, 3), (SDTSAR, 3), (SDBCR, 2), (MSTR, 2)];

const SDCSR: u8 = 0x00;
const SDCSR_GO: u8 = 1 << 0;
const SDCSR_FS: u8 = 1 << 1;
const SDCSR_SAIR: u8 = 1 << 4;
const SDCSR_TAIT: u8 = 1 << 5;
const SDCSR_EI_SDC: u8 = 1 << 7;
/// The SDCSR bits that clear when a transfer ends or stops. Software can only
/// set them: writing 0 leaves them as they are (p.114).
const SDCSR_ACTIVE: u8 = SDCSR_GO | SDCSR_FS | SDCSR_SAIR | SDCSR_TAIT;
const SDSSAR: u8 = 0x02;
const SDTSAR: u8 = 0x06;
const SDBCR: u8 = 0x0A;
const MSTR: u8 = 0x0C;

/// MSTR.MS_TMR, the timeout in milliseconds.
const MSTR_TIMEOUT: u16 = 0x03FF;
/// MSTR.ST_TMR: the timer counts.
const MSTR_START: u16 = 1 << 12;
/// MSTR.RS_TMR: writing 1 resets the count, and the bit then reads 0.
const MSTR_RESET: u16 = 1 << 13;
/// MSTR.EI_STT: a timeout raises INT5.
const MSTR_INTERRUPT: u16 = 1 << 15;
/// MSTR after reset.
const MSTR_RESET_VALUE: u16 = 0x0001;

/// The register block, the millisecond timer and the status they report.
#[derive(Debug, Clone)]
pub struct DmaTimer {
    /// Register bytes by index, LSB of each register first.
    file: [u8; 16],
    /// Bytes written to DDR since the last DCIR write.
    pending: Vec<u8>,
    /// Next register byte a DDR read returns.
    cursor: usize,
    status: u8,
    /// Clocks since the last 1 ms pulse.
    clocks: u64,
    /// Pulses since the timer last restarted.
    elapsed_ms: u16,
}

impl Default for DmaTimer {
    fn default() -> Self {
        Self::new()
    }
}

impl DmaTimer {
    /// The block after reset.
    #[must_use]
    pub fn new() -> Self {
        let mut file = [0; 16];
        file[usize::from(MSTR)..usize::from(MSTR) + 2]
            .copy_from_slice(&MSTR_RESET_VALUE.to_le_bytes());
        Self {
            file,
            pending: Vec::new(),
            cursor: 0,
            status: 0,
            clocks: 0,
            elapsed_ms: 0,
        }
    }

    /// Reads DDR: the next byte of the register DCIR selected.
    pub fn read_data(&mut self) -> u8 {
        let byte = self.file.get(self.cursor).copied().unwrap_or(0);
        self.cursor += 1;
        byte
    }

    /// Writes DDR: one more byte, LSB first, for the next DCIR write.
    pub fn write_data(&mut self, value: u8) {
        self.pending.push(value);
    }

    /// Reads SDSTSR, which clears it.
    pub fn read_status(&mut self) -> u8 {
        std::mem::take(&mut self.status)
    }

    /// Writes DCIR: stores the bytes written to DDR in the register at `index`, if
    /// there are any, and selects it for DDR reads.
    ///
    /// # Errors
    ///
    /// Returns [`Fault::Unmodeled`] for an index that is not in Table 17, for more
    /// DDR bytes than the register holds, and for an MSTR timeout of 0.
    pub fn write_command(&mut self, index: u8) -> Result<(), Fault> {
        let pending = std::mem::take(&mut self.pending);
        if index == ABORT {
            return Ok(());
        }
        let width = REGISTERS
            .iter()
            .find(|&&(start, _)| start == index)
            .map(|&(_, width)| width)
            .ok_or(Fault::Unmodeled {
                what: "software DMA and millisecond timer register",
                address: u32::from(index),
            })?;
        if pending.len() > width {
            return Err(Fault::Unmodeled {
                what: "DDR bytes beyond the register",
                address: u32::from(index),
            });
        }
        let start = usize::from(index);
        self.cursor = start;
        if pending.is_empty() {
            return Ok(());
        }
        if index == SDCSR {
            self.write_sdcsr(pending[0]);
            return Ok(());
        }
        self.file[start..start + pending.len()].copy_from_slice(&pending);
        match index {
            MSTR => self.write_mstr(),
            _ => Ok(()),
        }
    }

    /// Writes SDCSR. GO, FS, SAIR and TAIT accept only 1s, EI_SDC takes the
    /// written value, and DMAERR and the reserved bits ignore writes (p.114).
    fn write_sdcsr(&mut self, value: u8) {
        let sdcsr = &mut self.file[usize::from(SDCSR)];
        *sdcsr = (*sdcsr & SDCSR_ACTIVE) | (value & SDCSR_ACTIVE) | (value & SDCSR_EI_SDC);
        if *sdcsr & SDCSR_FS != 0 {
            // Transfers run when the bus is granted, so stopping one only
            // withdraws a request that has not started.
            *sdcsr &= !SDCSR_ACTIVE;
        }
    }

    fn register(&self, index: u8, width: usize) -> u32 {
        let start = usize::from(index);
        let mut bytes = [0; 4];
        bytes[..width].copy_from_slice(&self.file[start..start + width]);
        u32::from_le_bytes(bytes)
    }

    /// Whether a software DMA transfer waits for the xDATA bus.
    #[must_use]
    pub fn dma_requested(&self) -> bool {
        self.file[usize::from(SDCSR)] & SDCSR_GO != 0
    }

    /// Runs the requested software DMA transfer once software granted the bus.
    /// Returns whether its completion raises INT5.
    ///
    /// # Errors
    ///
    /// Returns [`Fault::Unmodeled`] for a request that the datasheet says ends in
    /// DMAERR, and [`Fault::UnmappedXdata`] for an address outside xDATA.
    pub fn transfer(&mut self, xram: &mut [u8], toe: &Toe) -> Result<bool, Fault> {
        let command = self.file[usize::from(SDCSR)];
        if command & SDCSR_GO == 0 {
            return Ok(false);
        }
        let source = self.register(SDSSAR, 3);
        let target = self.register(SDTSAR, 3);
        let count = self.register(SDBCR, 2);
        let error = |reason| Fault::Unmodeled {
            what: reason,
            address: source,
        };
        if count == 0 {
            return Err(error("software DMA of 0 bytes (DMAERR)"));
        }
        if source == target {
            return Err(error("software DMA onto its source (DMAERR)"));
        }
        let ring = |selected: bool, transmit: bool| -> Result<Option<Ring>, Fault> {
            if !selected {
                return Ok(None);
            }
            let bdp = toe.bdp(xram.len())?;
            let ring = if transmit {
                bdp.transmit_ring(xram)?
            } else {
                bdp.receive_ring(xram)?
            };
            Ok(Some(ring))
        };
        let source_ring = ring(command & SDCSR_SAIR != 0, false)?;
        let target_ring = ring(command & SDCSR_TAIT != 0, true)?;
        let page_of = |address: u32| u16::try_from(address >> 8).unwrap_or(u16::MAX);
        if source_ring.is_some_and(|ring| !ring.contains(page_of(source))) {
            return Err(error("software DMA source outside the RPBR (DMAERR)"));
        }
        if target_ring.is_some_and(|ring| !ring.contains(page_of(target))) {
            return Err(error("software DMA target outside the TPBR (DMAERR)"));
        }
        let locate = |ring: Option<Ring>, start: u32, offset: u32| -> usize {
            let linear = start.saturating_add(offset);
            let index = |value: u32| usize::try_from(value).unwrap_or(usize::MAX);
            match ring {
                Some(ring) => ring.address(page_of(start), index(start % 0x100 + offset)),
                None => index(linear),
            }
        };
        // The bytes each side touches, following a ring through its wrap. For two
        // linear blocks this is the datasheet's overlap test.
        let span = |ring: Option<Ring>, start: u32| -> Vec<Range<usize>> {
            let mut ranges: Vec<Range<usize>> = Vec::new();
            for offset in 0..count {
                let index = locate(ring, start, offset);
                match ranges.last_mut() {
                    Some(range) if range.end == index => range.end += 1,
                    _ => ranges.push(index..index.saturating_add(1)),
                }
            }
            ranges
        };
        let sources = span(source_ring, source);
        let targets = span(target_ring, target);
        let overlaps = sources.iter().any(|from| {
            targets
                .iter()
                .any(|to| from.start < to.end && to.start < from.end)
        });
        if overlaps {
            return Err(error("software DMA between overlapping blocks (DMAERR)"));
        }
        let unmapped = |index: usize| Fault::UnmappedXdata {
            address: u32::try_from(index).unwrap_or(u32::MAX),
        };
        for offset in 0..count {
            let from = locate(source_ring, source, offset);
            let to = locate(target_ring, target, offset);
            let byte = *xram.get(from).ok_or_else(|| unmapped(from))?;
            *xram.get_mut(to).ok_or_else(|| unmapped(to))? = byte;
        }
        self.file[usize::from(SDCSR)] &= !SDCSR_ACTIVE;
        self.status |= SDSTSR_SDC;
        Ok(command & SDCSR_EI_SDC != 0)
    }

    fn mstr(&self) -> u16 {
        let start = usize::from(MSTR);
        u16::from_le_bytes([self.file[start], self.file[start + 1]])
    }

    fn write_mstr(&mut self) -> Result<(), Fault> {
        let mut mstr = self.mstr();
        if mstr & MSTR_RESET != 0 {
            self.clocks = 0;
            self.elapsed_ms = 0;
            mstr &= !MSTR_RESET;
            let start = usize::from(MSTR);
            self.file[start..start + 2].copy_from_slice(&mstr.to_le_bytes());
        }
        if mstr & MSTR_START != 0 && mstr & MSTR_TIMEOUT == 0 {
            // The datasheet gives 1–1024 ms but not what a timeout of 0 does.
            return Err(Fault::Unmodeled {
                what: "millisecond timer timeout of 0",
                address: u32::from(MSTR),
            });
        }
        Ok(())
    }

    /// Advances the millisecond timer by `clocks` system clocks. Returns whether
    /// INT5 is raised.
    pub fn tick(&mut self, clocks: u64, clock: SystemClock) -> bool {
        let mstr = self.mstr();
        if mstr & MSTR_START == 0 {
            return false;
        }
        let pulse = clock.hz() / 1000;
        let timeout = mstr & MSTR_TIMEOUT;
        self.clocks += clocks;
        let mut interrupt = false;
        while self.clocks >= pulse {
            self.clocks -= pulse;
            self.elapsed_ms += 1;
            if self.elapsed_ms >= timeout {
                self.elapsed_ms = 0;
                self.status |= SDSTSR_STT;
                interrupt |= mstr & MSTR_INTERRUPT != 0;
            }
        }
        interrupt
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program_mstr(block: &mut DmaTimer, value: u16) -> Result<(), Fault> {
        for byte in value.to_le_bytes() {
            block.write_data(byte);
        }
        block.write_command(MSTR)
    }

    #[test]
    fn registers_round_trip_lsb_first() {
        let mut block = DmaTimer::new();
        block.write_command(MSTR).expect("select");
        assert_eq!([block.read_data(), block.read_data()], [0x01, 0x00]);
        for byte in [0x11, 0x22, 0x33] {
            block.write_data(byte);
        }
        block.write_command(0x06).expect("SDTSAR");
        block.write_command(0x06).expect("select");
        assert_eq!(
            [block.read_data(), block.read_data(), block.read_data()],
            [0x11, 0x22, 0x33]
        );
    }

    #[test]
    fn timer_times_out_every_period_and_raises_int5() {
        let mut block = DmaTimer::new();
        program_mstr(&mut block, 0x900A).expect("10 ms, interrupt, start");
        let per_ms = SystemClock::Mhz50.hz() / 1000;
        assert!(!block.tick(9 * per_ms, SystemClock::Mhz50));
        assert_eq!(block.read_status(), 0);
        assert!(block.tick(per_ms, SystemClock::Mhz50));
        assert_eq!(block.read_status(), SDSTSR_STT);
        assert_eq!(block.read_status(), 0, "cleared by the read");
        assert!(
            block.tick(10 * per_ms, SystemClock::Mhz50),
            "restarts from 0"
        );
    }

    #[test]
    fn timer_without_interrupt_only_sets_status() {
        let mut block = DmaTimer::new();
        program_mstr(&mut block, 0x1001).expect("1 ms, start");
        assert!(!block.tick(SystemClock::Mhz25.hz() / 1000, SystemClock::Mhz25));
        assert_eq!(block.read_status(), SDSTSR_STT);
    }

    #[test]
    fn reset_bit_restarts_the_count_and_self_clears() {
        let mut block = DmaTimer::new();
        program_mstr(&mut block, 0x9002).expect("2 ms");
        let per_ms = SystemClock::Mhz100.hz() / 1000;
        assert!(!block.tick(per_ms, SystemClock::Mhz100));
        program_mstr(&mut block, 0xB002).expect("reset");
        assert!(!block.tick(per_ms, SystemClock::Mhz100), "count restarted");
        assert!(block.tick(per_ms, SystemClock::Mhz100));
        block.write_command(MSTR).expect("select");
        assert_eq!([block.read_data(), block.read_data()], [0x02, 0x90]);
    }

    #[test]
    fn unmodeled_uses_fault() {
        let mut block = DmaTimer::new();
        assert!(program_mstr(&mut block, 0x1000).is_err(), "timeout 0");
        assert!(block.write_command(0x01).is_err(), "not a register");
        for byte in [1, 2, 3] {
            block.write_data(byte);
        }
        assert!(block.write_command(MSTR).is_err(), "too many bytes");
        block.write_data(1);
        assert_eq!(block.write_command(ABORT), Ok(()));
        assert_eq!(block.write_command(SDCSR), Ok(()), "abort dropped the byte");
    }

    /// Programs a software DMA request: SDSSAR, SDTSAR, SDBCR, then SDCSR.
    fn request(block: &mut DmaTimer, source: u32, target: u32, count: u16, command: u8) {
        for (index, bytes) in [
            (SDSSAR, &source.to_le_bytes()[..3]),
            (SDTSAR, &target.to_le_bytes()[..3]),
            (SDBCR, &count.to_le_bytes()[..]),
            (SDCSR, &[command][..]),
        ] {
            for &byte in bytes {
                block.write_data(byte);
            }
            block.write_command(index).expect("program");
        }
    }

    #[test]
    fn software_dma_copies_once_the_bus_is_granted() {
        let mut block = DmaTimer::new();
        let toe = Toe::new();
        let mut xram = vec![0; 0x8000];
        xram[0x1000..0x1100].fill(0x5A);
        request(&mut block, 0x1000, 0x2000, 0x100, SDCSR_EI_SDC | SDCSR_GO);
        assert!(block.dma_requested());
        assert_eq!(xram[0x2000], 0, "nothing moves before the grant");
        assert_eq!(block.transfer(&mut xram, &toe), Ok(true), "INT5");
        assert!(!block.dma_requested());
        assert!(xram[0x2000..0x2100].iter().all(|&byte| byte == 0x5A));
        assert_eq!(xram[0x2100], 0);
        assert_eq!(block.read_status(), SDSTSR_SDC);
        block.write_command(SDCSR).expect("select");
        assert_eq!(block.read_data(), SDCSR_EI_SDC, "GO cleared");
    }

    #[test]
    fn ring_aware_source_wraps_at_the_end_of_the_rpbr() {
        let mut block = DmaTimer::new();
        let mut xram = vec![0; 0x8000];
        let toe = rpbr(&mut xram);
        xram[0x6FFE..0x7000].copy_from_slice(&[1, 2]);
        xram[0x5800..0x5802].copy_from_slice(&[3, 4]);
        request(&mut block, 0x6FFE, 0x1000, 4, SDCSR_SAIR | SDCSR_GO);
        assert_eq!(block.transfer(&mut xram, &toe), Ok(false));
        assert_eq!(&xram[0x1000..0x1004], &[1, 2, 3, 4]);

        request(&mut block, 0x1000, 0x2000, 4, SDCSR_SAIR | SDCSR_GO);
        assert!(
            block.transfer(&mut xram, &toe).is_err(),
            "source outside the RPBR"
        );
    }

    /// A TOE with its BDP at page 0x57 and the RPBR at pages 0x58–0x6F.
    fn rpbr(xram: &mut [u8]) -> Toe {
        let mut toe = Toe::new();
        for (offset, page) in [(0x02, 0x58_u16), (0x04, 0x6F)] {
            xram[0x5700 + offset..0x5702 + offset].copy_from_slice(&page.to_be_bytes());
        }
        for byte in [0x57, 0x00] {
            toe.write_data(byte);
        }
        toe.write_command(0x22).expect("TL4BDPR");
        toe
    }

    #[test]
    fn overlapping_ring_aware_copies_stop_before_writing() {
        let mut xram = vec![0; 0x8000];
        let toe = rpbr(&mut xram);
        // (source in the RPBR, linear target, bytes): within one span, then a
        // target that the source reaches only after wrapping to the ring's start.
        for (source, target, count) in [(0x6000, 0x6002, 4), (0x6FFE, 0x5801, 4)] {
            let mut block = DmaTimer::new();
            xram[0x5800..0x7000].fill(0xA5);
            request(&mut block, source, target, count, SDCSR_SAIR | SDCSR_GO);
            assert!(
                block.transfer(&mut xram, &toe).is_err(),
                "{source:#x} to {target:#x}"
            );
            assert!(
                xram[0x5800..0x7000].iter().all(|&byte| byte == 0xA5),
                "{source:#x} to {target:#x}: nothing written"
            );
            assert_eq!(block.read_status(), 0, "no completion");
        }
        let mut block = DmaTimer::new();
        request(&mut block, 0x6FFE, 0x5802, 4, SDCSR_SAIR | SDCSR_GO);
        assert_eq!(
            block.transfer(&mut xram, &toe),
            Ok(false),
            "the wrapped source ends just before the target"
        );
    }

    #[test]
    fn sdcsr_writes_keep_a_requested_transfer() {
        let mut block = DmaTimer::new();
        request(&mut block, 0x100, 0x200, 4, SDCSR_GO);
        for byte in [SDCSR_EI_SDC, 0x04 | 0x08 | 0x40] {
            block.write_data(byte);
            block.write_command(SDCSR).expect("write SDCSR");
            assert!(block.dma_requested(), "writing {byte:#04x} keeps GO");
        }
        block.write_command(SDCSR).expect("select");
        assert_eq!(
            block.read_data(),
            SDCSR_GO,
            "EI_SDC follows the last write; DMAERR and reserved bits stay 0"
        );
        let toe = Toe::new();
        let mut xram = vec![0; 0x8000];
        xram[0x100..0x104].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(block.transfer(&mut xram, &toe), Ok(false));
        assert_eq!(&xram[0x200..0x204], &[1, 2, 3, 4]);
    }

    #[test]
    fn dmaerr_requests_stop_and_force_stop_withdraws() {
        let mut block = DmaTimer::new();
        let toe = Toe::new();
        let mut xram = vec![0; 0x8000];
        for (source, target, count) in [(0x100, 0x200, 0), (0x100, 0x100, 4), (0x100, 0x102, 4)] {
            request(&mut block, source, target, count, SDCSR_GO);
            assert!(
                block.transfer(&mut xram, &toe).is_err(),
                "{source:#x} {target:#x} {count}"
            );
        }
        request(&mut block, 0x100, 0x200, 4, SDCSR_GO);
        request(&mut block, 0x100, 0x200, 4, SDCSR_FS);
        assert!(!block.dma_requested());
    }
}

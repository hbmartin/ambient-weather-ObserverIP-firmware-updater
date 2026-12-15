//! UART 0 and UART 1, standard 8051 serial ports (datasheet §4.12.2–4.12.3).
//!
//! Transmission starts on the first bit clock after SBUF is written and TI is set at
//! the start of the stop bit: the 10th bit clock in mode 1 and the 11th in modes 2
//! and 3 (Figure 87). Bytes the firmware transmits collect in an output buffer;
//! bytes queued with [`SerialPort::send`] arrive one frame time apart while
//! reception is enabled. In asynchronous modes a new frame shifts in while RI is
//! set. If RI remains set at completion, the unread byte stays in SBUF.

use std::collections::VecDeque;

use crate::periph::timers::{BaudSource, Overflows};

const SCON_RI: u8 = 1 << 0;
const SCON_TI: u8 = 1 << 1;
const SCON_RB8: u8 = 1 << 2;
const SCON_REN: u8 = 1 << 4;

/// Bit clocks from SBUF write to TI in each mode (Figures 86–89).
const TRANSMIT_BIT_CLOCKS: [u32; 4] = [9, 10, 11, 11];
/// Bit clocks in one received frame: start, data, optional 9th bit, stop.
const RECEIVE_BIT_CLOCKS: [u32; 4] = [8, 10, 11, 11];

/// How a port's bit clock is derived in modes 1 and 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Port {
    /// UART0: Timer 1 or Timer 2 per T2CON.TCLK/RCLK, doubled by PCON.SMOD0.
    Uart0,
    /// UART1: Timer 1 only, doubled by PCON.SMOD1.
    Uart1,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct BitClock {
    phase: u64,
}

impl BitClock {
    fn advance(&mut self, ticks: u64, divider: u64) -> u32 {
        self.phase += ticks;
        let clocks = self.phase / divider;
        self.phase %= divider;
        u32::try_from(clocks).unwrap_or(u32::MAX)
    }
}

/// One UART's SCON and SBUF with its transmit and receive shifters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialPort {
    port: Port,
    scon: u8,
    receive_buffer: u8,
    transmitting: Option<(u8, u32)>,
    receiving: Option<(u8, u32)>,
    transmit_clock: BitClock,
    receive_clock: BitClock,
    output: Vec<u8>,
    input: VecDeque<u8>,
}

impl SerialPort {
    /// A port in its reset state: SCON and SBUF read 0.
    #[must_use]
    pub fn new(port: Port) -> Self {
        Self {
            port,
            scon: 0,
            receive_buffer: 0,
            transmitting: None,
            receiving: None,
            transmit_clock: BitClock::default(),
            receive_clock: BitClock::default(),
            output: Vec::new(),
            input: VecDeque::new(),
        }
    }

    /// Returns the port to its reset state, keeping bytes the host has not yet
    /// taken and bytes queued for reception.
    pub fn reset(&mut self) {
        let output = std::mem::take(&mut self.output);
        let input = std::mem::take(&mut self.input);
        *self = Self {
            output,
            input,
            ..Self::new(self.port)
        };
    }

    /// Reads SCON.
    #[must_use]
    pub fn scon(&self) -> u8 {
        self.scon
    }

    /// Writes SCON; RI and TI can be set or cleared by software.
    pub fn set_scon(&mut self, value: u8) {
        self.scon = value;
        if value & SCON_REN == 0 {
            self.receiving = None;
        }
    }

    /// Reads SBUF, the receive register.
    #[must_use]
    pub fn sbuf(&self) -> u8 {
        self.receive_buffer
    }

    /// Writes SBUF, starting a transmission.
    pub fn set_sbuf(&mut self, value: u8) {
        let mode = usize::from(self.scon >> 6);
        self.transmitting = Some((value, TRANSMIT_BIT_CLOCKS[mode]));
    }

    /// Whether TI or RI requests an interrupt.
    #[must_use]
    pub fn interrupt_pending(&self) -> bool {
        self.scon & (SCON_TI | SCON_RI) != 0
    }

    /// Takes the bytes transmitted since the last call.
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.output)
    }

    /// Queues bytes for the port to receive, as if sent by the device on its line.
    pub fn send(&mut self, bytes: &[u8]) {
        self.input.extend(bytes);
    }

    /// Advances the shifters by `clocks` system clocks and the timer overflows that
    /// happened during them.
    ///
    /// `pcon` supplies SMOD0 (bit 7) and SMOD1 (bit 6); `transmit_source` and
    /// `receive_source` are UART0's T2CON.TCLK and RCLK selections.
    pub fn tick(
        &mut self,
        clocks: u64,
        overflows: Overflows,
        pcon: u8,
        transmit_source: BaudSource,
        receive_source: BaudSource,
    ) {
        let mode = usize::from(self.scon >> 6);
        let doubled = match self.port {
            Port::Uart0 => pcon & 0x80 != 0,
            Port::Uart1 => pcon & 0x40 != 0,
        };
        let transmit = self.bit_clocks(true, clocks, overflows, doubled, transmit_source);
        let receive = self.bit_clocks(false, clocks, overflows, doubled, receive_source);

        if let Some((byte, remaining)) = self.transmitting {
            if transmit >= remaining {
                self.transmitting = None;
                self.output.push(byte);
                self.scon |= SCON_TI;
            } else {
                self.transmitting = Some((byte, remaining - transmit));
            }
        }

        self.receive_frames(mode, receive);
    }

    fn receive_frames(&mut self, mode: usize, mut clocks: u32) {
        while clocks != 0 && self.scon & SCON_REN != 0 {
            let (byte, remaining) = if let Some(frame) = self.receiving.take() {
                frame
            } else {
                // Only synchronous mode starts on RI clear (§4.12.2).
                if mode == 0 && self.scon & SCON_RI != 0 {
                    return;
                }
                let Some(byte) = self.input.pop_front() else {
                    return;
                };
                (byte, RECEIVE_BIT_CLOCKS[mode])
            };
            if clocks < remaining {
                self.receiving = Some((byte, remaining - clocks));
                return;
            }
            clocks -= remaining;
            if self.scon & SCON_RI == 0 {
                self.receive_buffer = byte;
                // In mode 1 the stop bit (always 1) lands in RB8 (§4.12.2).
                self.scon |= SCON_RI | if mode == 1 { SCON_RB8 } else { 0 };
            }
        }
    }

    fn bit_clocks(
        &mut self,
        transmit: bool,
        clocks: u64,
        overflows: Overflows,
        doubled: bool,
        source: BaudSource,
    ) -> u32 {
        let mode = self.scon >> 6;
        let clock = if transmit {
            &mut self.transmit_clock
        } else {
            &mut self.receive_clock
        };
        match mode {
            0 => clock.advance(clocks, 12),
            2 => clock.advance(clocks, if doubled { 32 } else { 64 }),
            _ => match (self.port, source) {
                (Port::Uart0, BaudSource::Timer2) => clock.advance(u64::from(overflows.timer2), 16),
                _ => clock.advance(u64::from(overflows.timer1), if doubled { 16 } else { 32 }),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODE_1: u8 = 0x40;

    fn timer1(overflows: u32) -> Overflows {
        Overflows {
            timer1: overflows,
            timer2: 0,
        }
    }

    #[test]
    fn mode_1_sets_ti_at_the_stop_bit() {
        let mut port = SerialPort::new(Port::Uart0);
        port.set_scon(MODE_1);
        port.set_sbuf(b'U');
        // SMOD0 = 0: one bit clock per 32 Timer 1 overflows.
        port.tick(0, timer1(32 * 9), 0, BaudSource::Timer1, BaudSource::Timer1);
        assert!(!port.interrupt_pending());
        port.tick(0, timer1(32), 0, BaudSource::Timer1, BaudSource::Timer1);
        assert!(port.interrupt_pending());
        assert_eq!(port.take_output(), b"U");
    }

    #[test]
    fn timer_2_and_smod_select_the_bit_clock() {
        let mut port = SerialPort::new(Port::Uart0);
        port.set_scon(MODE_1);
        port.set_sbuf(b'A');
        let overflows = Overflows {
            timer1: 0,
            timer2: 16 * 10,
        };
        port.tick(0, overflows, 0, BaudSource::Timer2, BaudSource::Timer2);
        assert_eq!(port.take_output(), b"A");

        let mut port = SerialPort::new(Port::Uart1);
        port.set_scon(MODE_1);
        port.set_sbuf(b'B');
        port.tick(
            0,
            timer1(16 * 10),
            0x40,
            BaudSource::Timer2,
            BaudSource::Timer2,
        );
        assert_eq!(port.take_output(), b"B", "UART1 uses Timer 1 and SMOD1");
    }

    #[test]
    fn asynchronous_frames_shift_while_ri_is_set() {
        let mut port = SerialPort::new(Port::Uart0);
        port.set_scon(MODE_1 | SCON_REN);
        port.send(b"hi!");
        let receive = |port: &mut SerialPort, bits: u32| {
            port.tick(
                0,
                timer1(32 * bits),
                0,
                BaudSource::Timer1,
                BaudSource::Timer1,
            );
        };
        receive(&mut port, 15);
        assert_eq!((port.sbuf(), port.scon() & SCON_RI), (b'h', SCON_RI));
        port.set_scon(MODE_1 | SCON_REN);
        receive(&mut port, 4);
        assert_eq!(port.scon() & SCON_RI, 0);
        receive(&mut port, 1);
        assert_eq!((port.sbuf(), port.scon() & SCON_RI), (b'i', SCON_RI));

        receive(&mut port, 10);
        assert_eq!(port.sbuf(), b'i', "the unread byte survives an overrun");
        port.set_scon(MODE_1 | SCON_REN);
        receive(&mut port, 10);
        assert_eq!(port.scon() & SCON_RI, 0, "the overrun byte was dropped");
    }

    #[test]
    fn mode_zero_waits_for_ri_to_clear() {
        let mut port = SerialPort::new(Port::Uart0);
        port.set_scon(SCON_REN | SCON_RI);
        port.send(b"x");
        let tick = |port: &mut SerialPort| {
            port.tick(
                12 * 8,
                Overflows::default(),
                0,
                BaudSource::Timer1,
                BaudSource::Timer1,
            );
        };
        tick(&mut port);
        assert_eq!(port.sbuf(), 0);
        port.set_scon(SCON_REN);
        tick(&mut port);
        assert_eq!(port.sbuf(), b'x');
    }
}

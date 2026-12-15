//! Timers 0, 1, and 2 (datasheet §4.11.1–4.11.3).
//!
//! Timers 0 and 1 count every 12 or 4 system clocks (CKCON.T0M/T1M) in the four
//! standard 8051 modes; Timer 2 counts every 12 or 4 clocks (CKCON.T2M) in
//! auto-reload or capture mode, or every 2 clocks as UART0's baud generator
//! (Figure 84). Counting from the TMx_CK pins and gating by TMx_GT depend on board
//! wiring that is not modeled, so a running timer configured for either faults.

use crate::board::Fault;

/// SFR addresses (Table 25).
pub mod sfr {
    /// Timer 0, 1 configuration.
    pub const TCON: u8 = 0x88;
    /// Timer 0, 1 control mode.
    pub const TMOD: u8 = 0x89;
    /// Timer 0 low byte.
    pub const TL0: u8 = 0x8A;
    /// Timer 1 low byte.
    pub const TL1: u8 = 0x8B;
    /// Timer 0 high byte.
    pub const TH0: u8 = 0x8C;
    /// Timer 1 high byte.
    pub const TH1: u8 = 0x8D;
    /// Timer 2 configuration.
    pub const T2CON: u8 = 0xC8;
    /// Timer 2 reload or capture, low byte.
    pub const RLDL: u8 = 0xCA;
    /// Timer 2 reload or capture, high byte.
    pub const RLDH: u8 = 0xCB;
    /// Timer 2 low byte.
    pub const TL2: u8 = 0xCC;
    /// Timer 2 high byte.
    pub const TH2: u8 = 0xCD;
}

const TCON_TR0: u8 = 1 << 4;
const TCON_TF0: u8 = 1 << 5;
const TCON_TR1: u8 = 1 << 6;
const TCON_TF1: u8 = 1 << 7;

const TMOD_GATE: u8 = 0x08;
const TMOD_COUNTER: u8 = 0x04;

const T2CON_CPRL2: u8 = 1 << 0;
const T2CON_CT2: u8 = 1 << 1;
const T2CON_TR2: u8 = 1 << 2;
const T2CON_TCLK: u8 = 1 << 4;
const T2CON_RCLK: u8 = 1 << 5;
const T2CON_EXF2: u8 = 1 << 6;
const T2CON_TF2: u8 = 1 << 7;

const CKCON_T0M: u8 = 1 << 3;
const CKCON_T1M: u8 = 1 << 4;
const CKCON_T2M: u8 = 1 << 5;

/// Timer 2 in baud-generator mode counts every 2 system clocks (Figure 84).
const T2_BAUD_DIVIDER: u64 = 2;

/// Overflows that clock the UARTs during one [`Timers::tick`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Overflows {
    /// Timer 1 overflows, which clock UART0 and UART1.
    pub timer1: u32,
    /// Timer 2 overflows in baud-generator mode, which clock UART0.
    pub timer2: u32,
}

/// Which clock UART0's transmitter and receiver use, from T2CON.TCLK/RCLK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaudSource {
    /// Timer 1 overflows, halved unless PCON.SMOD0 is set.
    Timer1,
    /// Timer 2 overflows.
    Timer2,
}

/// The three timers' registers and prescalers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Timers {
    tcon: u8,
    tmod: u8,
    tl0: u8,
    th0: u8,
    tl1: u8,
    th1: u8,
    t2con: u8,
    rldl: u8,
    rldh: u8,
    tl2: u8,
    th2: u8,
    /// System clocks accumulated toward the next count of each timer.
    phase: [u64; 3],
}

impl Timers {
    /// Timers in their reset state: every register reads 0.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads a timer SFR, or `None` if `address` is not one.
    #[must_use]
    pub fn read(&self, address: u8) -> Option<u8> {
        Some(match address {
            sfr::TCON => self.tcon,
            sfr::TMOD => self.tmod,
            sfr::TL0 => self.tl0,
            sfr::TL1 => self.tl1,
            sfr::TH0 => self.th0,
            sfr::TH1 => self.th1,
            sfr::T2CON => self.t2con,
            sfr::RLDL => self.rldl,
            sfr::RLDH => self.rldh,
            sfr::TL2 => self.tl2,
            sfr::TH2 => self.th2,
            _ => return None,
        })
    }

    /// Writes a timer SFR; returns `false` if `address` is not one.
    pub fn write(&mut self, address: u8, value: u8) -> bool {
        match address {
            sfr::TCON => self.tcon = value,
            sfr::TMOD => self.tmod = value,
            sfr::TL0 => self.tl0 = value,
            sfr::TL1 => self.tl1 = value,
            sfr::TH0 => self.th0 = value,
            sfr::TH1 => self.th1 = value,
            sfr::T2CON => self.t2con = value,
            sfr::RLDL => self.rldl = value,
            sfr::RLDH => self.rldh = value,
            sfr::TL2 => self.tl2 = value,
            sfr::TH2 => self.th2 = value,
            _ => return false,
        }
        true
    }

    /// TCON's value, which also holds the INT0 and INT1 flags.
    #[must_use]
    pub fn tcon(&self) -> u8 {
        self.tcon
    }

    /// Replaces TCON, for the external-interrupt logic that shares it.
    pub fn set_tcon(&mut self, value: u8) {
        self.tcon = value;
    }

    /// Timer 0's overflow flag, TCON.TF0.
    #[must_use]
    pub fn timer0_flag(&self) -> bool {
        self.tcon & TCON_TF0 != 0
    }

    /// Timer 1's overflow flag, TCON.TF1.
    #[must_use]
    pub fn timer1_flag(&self) -> bool {
        self.tcon & TCON_TF1 != 0
    }

    /// Timer 2's interrupt flags, T2CON.TF2 or EXF2.
    #[must_use]
    pub fn timer2_flag(&self) -> bool {
        self.t2con & (T2CON_TF2 | T2CON_EXF2) != 0
    }

    /// Clears TF0 when the CPU vectors to Timer 0 (Table 18).
    pub fn acknowledge_timer0(&mut self) {
        self.tcon &= !TCON_TF0;
    }

    /// Clears TF1 when the CPU vectors to Timer 1 (Table 18).
    pub fn acknowledge_timer1(&mut self) {
        self.tcon &= !TCON_TF1;
    }

    /// UART0's transmit clock source.
    #[must_use]
    pub fn uart0_transmit_source(&self) -> BaudSource {
        if self.t2con & T2CON_TCLK == 0 {
            BaudSource::Timer1
        } else {
            BaudSource::Timer2
        }
    }

    /// UART0's receive clock source.
    #[must_use]
    pub fn uart0_receive_source(&self) -> BaudSource {
        if self.t2con & T2CON_RCLK == 0 {
            BaudSource::Timer1
        } else {
            BaudSource::Timer2
        }
    }

    /// Advances all timers by `clocks` system clocks.
    ///
    /// # Errors
    ///
    /// Returns [`Fault::Unmodeled`] if a running timer counts or gates on a pin.
    pub fn tick(&mut self, clocks: u64, ckcon: u8) -> Result<Overflows, Fault> {
        let mut overflows = Overflows::default();
        let mode0 = self.tmod & 0x03;
        let mode1 = (self.tmod >> 4) & 0x03;

        let t0_runs = self.tcon & TCON_TR0 != 0;
        // In mode 3, TH0 counts on Timer 1's run bit and owns TF1 (§4.11.2).
        let th0_runs = mode0 == 3 && self.tcon & TCON_TR1 != 0;
        if t0_runs {
            Self::check_pins(self.tmod & 0x0F, 0)?;
        }
        let counts = Self::prescale(&mut self.phase[0], clocks, ckcon & CKCON_T0M != 0);
        if t0_runs || th0_runs {
            for _ in 0..counts {
                self.count_timer0(mode0, t0_runs, th0_runs);
            }
        }

        // Timer 1 holds in mode 3; while Timer 0 is in mode 3 it runs whenever it
        // is not in mode 3, since TR1 belongs to TH0 (§4.11.2).
        let t1_runs = mode1 != 3 && (mode0 == 3 || self.tcon & TCON_TR1 != 0);
        if t1_runs {
            Self::check_pins(self.tmod >> 4, 1)?;
        }
        let counts = Self::prescale(&mut self.phase[1], clocks, ckcon & CKCON_T1M != 0);
        if t1_runs {
            for _ in 0..counts {
                if self.count_timer1(mode1) {
                    overflows.timer1 += 1;
                    if mode0 != 3 {
                        self.tcon |= TCON_TF1;
                    }
                }
            }
        }

        if self.t2con & T2CON_TR2 != 0 {
            if self.t2con & T2CON_CT2 != 0 {
                return Err(pin_fault(2));
            }
            let baud = self.t2con & (T2CON_TCLK | T2CON_RCLK) != 0;
            let counts = if baud {
                self.phase[2] += clocks;
                let counts = self.phase[2] / T2_BAUD_DIVIDER;
                self.phase[2] %= T2_BAUD_DIVIDER;
                counts
            } else {
                Self::prescale(&mut self.phase[2], clocks, ckcon & CKCON_T2M != 0)
            };
            for _ in 0..counts {
                if self.count_timer2(baud) {
                    if baud {
                        overflows.timer2 += 1;
                    } else {
                        self.t2con |= T2CON_TF2;
                    }
                }
            }
        }
        Ok(overflows)
    }

    fn check_pins(mode_nibble: u8, timer: u32) -> Result<(), Fault> {
        if mode_nibble & (TMOD_COUNTER | TMOD_GATE) == 0 {
            Ok(())
        } else {
            Err(pin_fault(timer))
        }
    }

    /// Returns how many times a timer counts in `clocks`, dividing by 4 or 12.
    fn prescale(phase: &mut u64, clocks: u64, divide_by_4: bool) -> u64 {
        let divider = if divide_by_4 { 4 } else { 12 };
        *phase += clocks;
        let counts = *phase / divider;
        *phase %= divider;
        counts
    }

    fn count_timer0(&mut self, mode: u8, tl0_runs: bool, th0_runs: bool) {
        match mode {
            0 => {
                if tl0_runs && count_13_bit(&mut self.tl0, &mut self.th0) {
                    self.tcon |= TCON_TF0;
                }
            }
            1 => {
                if tl0_runs && count_16_bit(&mut self.tl0, &mut self.th0) {
                    self.tcon |= TCON_TF0;
                }
            }
            2 => {
                if tl0_runs && count_auto_reload(&mut self.tl0, self.th0) {
                    self.tcon |= TCON_TF0;
                }
            }
            _ => {
                if tl0_runs && count_8_bit(&mut self.tl0) {
                    self.tcon |= TCON_TF0;
                }
                if th0_runs && count_8_bit(&mut self.th0) {
                    self.tcon |= TCON_TF1;
                }
            }
        }
    }

    fn count_timer1(&mut self, mode: u8) -> bool {
        match mode {
            0 => count_13_bit(&mut self.tl1, &mut self.th1),
            1 => count_16_bit(&mut self.tl1, &mut self.th1),
            _ => count_auto_reload(&mut self.tl1, self.th1),
        }
    }

    fn count_timer2(&mut self, baud: bool) -> bool {
        let overflow = count_16_bit(&mut self.tl2, &mut self.th2);
        // Baud mode forces reload; otherwise CPRL2 = 0 selects reload (Table 26).
        if overflow && (baud || self.t2con & T2CON_CPRL2 == 0) {
            self.tl2 = self.rldl;
            self.th2 = self.rldh;
        }
        overflow
    }
}

/// A running timer that counts or gates on its TMx_CK or TMx_GT pin.
fn pin_fault(timer: u32) -> Fault {
    Fault::Unmodeled {
        what: "pin input of timer",
        address: timer,
    }
}

/// Mode 0: TH and the low five bits of TL form a 13-bit counter; TL's upper three
/// bits are left as they are.
fn count_13_bit(low: &mut u8, high: &mut u8) -> bool {
    let prescaler = (*low & 0x1F) + 1;
    *low = (*low & 0xE0) | (prescaler & 0x1F);
    if prescaler <= 0x1F {
        return false;
    }
    count_8_bit(high)
}

fn count_16_bit(low: &mut u8, high: &mut u8) -> bool {
    count_8_bit(low) && count_8_bit(high)
}

fn count_8_bit(register: &mut u8) -> bool {
    let (value, overflow) = register.overflowing_add(1);
    *register = value;
    overflow
}

fn count_auto_reload(low: &mut u8, reload: u8) -> bool {
    let overflow = count_8_bit(low);
    if overflow {
        *low = reload;
    }
    overflow
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIVIDE_BY_12: u8 = 0;

    #[test]
    fn mode_1_overflows_after_65536_counts_of_12_clocks() {
        let mut timers = Timers::new();
        timers.write(sfr::TMOD, 0x01);
        timers.write(sfr::TCON, TCON_TR0);
        timers
            .tick(65_535 * 12, DIVIDE_BY_12)
            .expect("internal clock");
        assert!(!timers.timer0_flag());
        timers.tick(12, DIVIDE_BY_12).expect("internal clock");
        assert!(timers.timer0_flag());
        timers.acknowledge_timer0();
        assert!(!timers.timer0_flag());
    }

    #[test]
    fn mode_2_reloads_and_reports_baud_overflows() {
        let mut timers = Timers::new();
        timers.write(sfr::TMOD, 0x20);
        timers.write(sfr::TH1, 0xFD);
        timers.write(sfr::TL1, 0xFD);
        timers.write(sfr::TCON, TCON_TR1);
        let overflows = timers.tick(3 * 4 * 10, CKCON_T1M).expect("internal clock");
        assert_eq!(overflows.timer1, 10);
        assert!(timers.timer1_flag());
        assert_eq!(timers.read(sfr::TL1), Some(0xFD));
    }

    #[test]
    fn mode_0_counts_through_a_5_bit_prescaler() {
        let mut timers = Timers::new();
        timers.write(sfr::TH0, 0xFF);
        timers.write(sfr::TL0, 0xE0);
        timers.write(sfr::TCON, TCON_TR0);
        timers.tick(31 * 4, CKCON_T0M).expect("internal clock");
        assert!(!timers.timer0_flag());
        timers.tick(4, CKCON_T0M).expect("internal clock");
        assert!(timers.timer0_flag());
        assert_eq!(
            timers.read(sfr::TL0),
            Some(0xE0),
            "upper bits are untouched"
        );
    }

    #[test]
    fn timer_2_baud_mode_counts_every_two_clocks_without_tf2() {
        let mut timers = Timers::new();
        timers.write(sfr::RLDH, 0xFF);
        timers.write(sfr::RLDL, 0xE6);
        timers.write(sfr::TH2, 0xFF);
        timers.write(sfr::TL2, 0xE6);
        timers.write(sfr::T2CON, T2CON_TCLK | T2CON_RCLK | T2CON_TR2);
        let overflows = timers
            .tick(26 * 2 * 3, DIVIDE_BY_12)
            .expect("internal clock");
        assert_eq!(overflows.timer2, 3);
        assert!(!timers.timer2_flag());
        assert_eq!(timers.uart0_transmit_source(), BaudSource::Timer2);
    }

    #[test]
    fn timer_2_auto_reload_sets_tf2() {
        let mut timers = Timers::new();
        timers.write(sfr::RLDH, 0xFF);
        timers.write(sfr::RLDL, 0x00);
        timers.write(sfr::TH2, 0xFF);
        timers.write(sfr::TL2, 0xFF);
        timers.write(sfr::T2CON, T2CON_TR2);
        timers.tick(12, DIVIDE_BY_12).expect("internal clock");
        assert!(timers.timer2_flag());
        assert_eq!(timers.read(sfr::TH2), Some(0xFF));
        assert_eq!(timers.read(sfr::TL2), Some(0x00));
    }

    #[test]
    fn split_th0_ignores_pin_controls_for_stopped_tl0() {
        let mut timers = Timers::new();
        timers.write(sfr::TMOD, 0x33 | TMOD_COUNTER | TMOD_GATE);
        timers.write(sfr::TH0, 0xFF);
        timers.write(sfr::TL0, 0x42);
        timers.write(sfr::TCON, TCON_TR1);
        timers.tick(12, 0).expect("TH0 uses the system clock");
        assert_eq!(timers.read(sfr::TH0), Some(0));
        assert_eq!(timers.read(sfr::TL0), Some(0x42));
        assert!(timers.timer1_flag());
    }

    #[test]
    fn pin_controlled_timers_fault() {
        let mut timers = Timers::new();
        timers.write(sfr::TMOD, TMOD_GATE | 0x01);
        timers.write(sfr::TCON, TCON_TR0);
        assert!(timers.tick(12, DIVIDE_BY_12).is_err());
    }
}

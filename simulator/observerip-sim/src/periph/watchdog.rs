//! The watchdog timer (datasheet §4.9.1–4.9.6).
//!
//! A free-running count of system clocks sets WDCON.WDIF each time it completes the
//! interval CKCON.WD selects: 2^17, 2^20, 2^23 or 2^26 clocks. WDIF requests the
//! watchdog interrupt until software clears it. With WDCON.EWT set, the CPU resets
//! 512 clocks after WDIF is set unless software strobes WDCON.RWT first, which also
//! restarts the count (Table 21). RWT and EWT change only through timed access
//! (§4.9.7); RWT always reads 0.
//!
//! After a watchdog reset the timer keeps running with EWT unchanged, and WTRF
//! records the cause. Only the reset pin clears WTRF; any other reset clears WDIF.

use crate::cpu::SfrWrite;

/// Watchdog control register.
pub const WDCON: u8 = 0xD8;

/// WDCON.RWT: restart the count.
const RWT: u8 = 1 << 0;
/// WDCON.EWT: a time-out resets the CPU.
const EWT: u8 = 1 << 1;
/// WDCON.WTRF: the last reset came from the watchdog.
const WTRF: u8 = 1 << 2;
/// WDCON.WDIF: the interval elapsed.
const WDIF: u8 = 1 << 3;
/// Clocks between WDIF and the reset it leads to.
const RESET_DELAY: u64 = 512;

/// The watchdog's count and WDCON.
#[derive(Debug, Clone, Default)]
pub struct Watchdog {
    /// EWT, WTRF and WDIF; RWT is never stored.
    wdcon: u8,
    count: u64,
    /// Clocks until a pending watchdog reset.
    reset_in: Option<u64>,
}

impl Watchdog {
    /// The watchdog after power-on: stopped from resetting, count at 0.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads WDCON.
    #[must_use]
    pub fn wdcon(&self) -> u8 {
        self.wdcon
    }

    /// Writes WDCON. RWT and EWT take effect only inside a timed-access window.
    pub fn set_wdcon(&mut self, value: u8, access: SfrWrite) {
        let mut writable = WTRF | WDIF;
        if access == SfrWrite::Timed {
            writable |= EWT;
            if value & RWT != 0 {
                self.count = 0;
                self.reset_in = None;
            }
        }
        self.wdcon = (self.wdcon & !writable) | (value & writable);
        if self.wdcon & EWT == 0 {
            self.reset_in = None;
        }
    }

    /// Whether WDIF requests the watchdog interrupt.
    #[must_use]
    pub fn interrupt_pending(&self) -> bool {
        self.wdcon & WDIF != 0
    }

    /// Advances the count by `clocks` system clocks at the interval CKCON selects.
    /// Returns whether the watchdog resets the CPU.
    pub fn tick(&mut self, clocks: u64, ckcon: u8) -> bool {
        if let Some(remaining) = self.reset_in {
            if clocks >= remaining {
                return true;
            }
            self.reset_in = Some(remaining - clocks);
        }
        let (elapsed, overflowed) = self.count.overflowing_add(clocks);
        let interval = 1_u64 << (17 + 3 * u32::from(ckcon >> 6));
        // All selectable intervals are powers of two, so the mask also wraps
        // the count correctly if the addition overflowed.
        self.count = elapsed & (interval - 1);
        if overflowed || elapsed >= interval {
            self.wdcon |= WDIF;
            if self.wdcon & EWT != 0 && self.reset_in.is_none() {
                if overflowed || elapsed - interval >= RESET_DELAY {
                    self.reset_in = Some(0);
                    return true;
                }
                self.reset_in = Some(RESET_DELAY - (elapsed - interval));
            }
        }
        false
    }

    /// Applies a reset: `by_watchdog` keeps EWT and sets WTRF; any other reset
    /// returns to the power-on state but keeps WTRF.
    pub fn reset(&mut self, by_watchdog: bool) {
        let kept = if by_watchdog {
            (self.wdcon & EWT) | WTRF
        } else {
            self.wdcon & WTRF
        };
        *self = Self {
            wdcon: kept,
            ..Self::default()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CKCON with WD = 0: 2^17 clocks.
    const SHORTEST: u8 = 0x07;

    #[test]
    fn interval_sets_wdif_without_resetting() {
        let mut watchdog = Watchdog::new();
        assert!(!watchdog.tick((1 << 17) - 1, SHORTEST));
        assert!(!watchdog.interrupt_pending());
        assert!(!watchdog.tick(1, SHORTEST));
        assert!(watchdog.interrupt_pending());
        assert!(!watchdog.tick(1 << 20, SHORTEST), "EWT is clear");
        watchdog.set_wdcon(0, SfrWrite::Normal);
        assert!(!watchdog.interrupt_pending(), "software clears WDIF");
    }

    #[test]
    fn interval_follows_ckcon_wd() {
        let mut watchdog = Watchdog::new();
        assert!(!watchdog.tick((1 << 26) - 1, 0xC7));
        assert!(!watchdog.interrupt_pending());
        assert!(!watchdog.tick(1, 0xC7));
        assert!(watchdog.interrupt_pending());
    }

    #[test]
    fn reset_follows_wdif_by_512_clocks_unless_rwt_is_strobed() {
        let mut watchdog = Watchdog::new();
        watchdog.set_wdcon(EWT, SfrWrite::Timed);
        assert!(!watchdog.tick(1 << 17, SHORTEST));
        assert!(!watchdog.tick(511, SHORTEST));
        watchdog.set_wdcon(EWT | RWT, SfrWrite::Timed);
        assert!(!watchdog.tick(1, SHORTEST), "RWT cancelled the reset");

        assert!(
            !watchdog.tick((1 << 17) - 1, SHORTEST),
            "RWT restarted the count"
        );
        assert!(!watchdog.tick(511, SHORTEST));
        assert!(watchdog.tick(1, SHORTEST));
        watchdog.reset(true);
        assert_eq!(
            watchdog.wdcon(),
            EWT | WTRF,
            "still enabled, cause recorded"
        );
    }

    #[test]
    fn batched_tick_resets_at_the_same_deadline_as_split_ticks() {
        let mut watchdog = Watchdog::new();
        watchdog.set_wdcon(EWT, SfrWrite::Timed);
        let mut split = watchdog.clone();
        assert!(!split.tick(1 << 17, SHORTEST));
        assert!(split.tick(RESET_DELAY, SHORTEST));
        assert!(watchdog.tick((1 << 17) + RESET_DELAY, SHORTEST));
    }

    #[test]
    fn protected_bits_need_timed_access() {
        let mut watchdog = Watchdog::new();
        watchdog.set_wdcon(EWT | WDIF, SfrWrite::Normal);
        assert_eq!(watchdog.wdcon(), WDIF);
        watchdog.set_wdcon(EWT | RWT, SfrWrite::Timed);
        assert_eq!(watchdog.wdcon(), EWT, "RWT reads 0");
    }

    #[test]
    fn other_resets_keep_only_wtrf() {
        let mut watchdog = Watchdog::new();
        watchdog.set_wdcon(EWT | WTRF | WDIF, SfrWrite::Timed);
        watchdog.reset(false);
        assert_eq!(watchdog.wdcon(), WTRF);
    }
}

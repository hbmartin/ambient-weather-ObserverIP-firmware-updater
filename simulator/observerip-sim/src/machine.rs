//! The CPU core attached to the board, stepping until something needs attention.

use std::error::Error;
use std::fmt;

use crate::board::{Board, Fault, Reset};
use crate::boot::TRAP_OPCODE;
use crate::cpu::{Cpu, Interrupt, Step, UndefinedOpcodeError};

/// Why the machine could not complete a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StepError {
    /// The core fetched the one opcode the 80390 leaves undefined.
    Undefined(UndefinedOpcodeError),
    /// The core took an interrupt whose vector the boot region traps.
    UnhandledInterrupt(Interrupt),
    /// A step took effect, then touched hardware that is not modeled.
    Fault {
        /// What the step executed: an instruction, or an interrupt entry.
        step: Step,
        /// What it touched.
        fault: Fault,
    },
}

impl fmt::Display for StepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Undefined(error) => error.fmt(f),
            Self::UnhandledInterrupt(source) => {
                write!(f, "{source} interrupt taken, but its vector traps")
            }
            Self::Fault {
                step: Step::Instruction { pc, .. },
                fault,
            } => write!(f, "instruction at {pc:#08x}: {fault}"),
            Self::Fault {
                step: Step::Interrupt(source),
                fault,
            } => write!(f, "{source} interrupt entry: {fault}"),
        }
    }
}

impl Error for StepError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Undefined(error) => Some(error),
            Self::UnhandledInterrupt(_) | Self::Fault { .. } => None,
        }
    }
}

/// A CPU core and the board it runs on.
///
/// A software reboot takes effect after the instruction that follows its
/// CSREPR.SW_RBT write; see [`Machine::step`].
#[derive(Debug)]
pub struct Machine {
    cpu: Cpu,
    board: Board,
    reset: Option<Reset>,
    /// A software reboot requested by an earlier instruction, applied once the
    /// next instruction has run.
    reboot_pending: bool,
}

impl Machine {
    /// Attaches a core in its reset state to `board`.
    #[must_use]
    pub fn new(board: Board) -> Self {
        Self {
            cpu: Cpu::new(),
            board,
            reset: None,
            reboot_pending: false,
        }
    }

    /// The CPU core.
    #[must_use]
    pub fn cpu(&self) -> &Cpu {
        &self.cpu
    }

    /// Mutable access to the CPU core.
    pub fn cpu_mut(&mut self) -> &mut Cpu {
        &mut self.cpu
    }

    /// The board.
    #[must_use]
    pub fn board(&self) -> &Board {
        &self.board
    }

    /// Mutable access to the board.
    pub fn board_mut(&mut self) -> &mut Board {
        &mut self.board
    }

    /// Executes one instruction or interrupt entry.
    ///
    /// A software or watchdog reset applies as soon as the step that requested it
    /// ends. A software reboot applies one instruction later: the 4.6.2 image writes
    /// CSREPR.SW_RBT at `0x03FFA3` and clears WDCON.WTRF in the next instruction,
    /// and it reboots forever if that clear never runs. The datasheet gives no
    /// latency for SW_RBT; one instruction is the project's ruling. Interrupt entries
    /// do not count as that instruction, and any other reset replaces the reboot.
    ///
    /// # Errors
    ///
    /// Returns an error if the opcode is undefined or the step touched hardware that
    /// is not modeled. A [`StepError::Fault`] names the step, whose other effects have
    /// already happened.
    pub fn step(&mut self) -> Result<Step, StepError> {
        let start = self.cpu.clocks();
        let step = self.cpu.step(&mut self.board).map_err(|error| {
            let vector = u8::try_from(error.pc).ok().and_then(Interrupt::from_vector);
            match vector {
                Some(source) if error.opcode == TRAP_OPCODE => {
                    StepError::UnhandledInterrupt(source)
                }
                _ => StepError::Undefined(error),
            }
        })?;
        let clocks = self.cpu.clocks() - start;
        self.board.tick(clocks, self.cpu.ckcon(), self.cpu.pcon());
        let reboot_due = self.reboot_pending && matches!(step, Step::Instruction { .. });
        match self.board.take_reset() {
            Some(Reset::Reboot) if !reboot_due => self.reboot_pending = true,
            Some(kind) => self.apply_reset(kind),
            None if reboot_due => self.apply_reset(Reset::Reboot),
            None => {}
        }
        match self.board.take_fault() {
            Some(fault) => Err(StepError::Fault { step, fault }),
            None => Ok(step),
        }
    }

    /// Applies a `kind` reset to the core and the board at once, as if the step
    /// that just ended had requested it. It cancels a pending software reboot and
    /// any reset the board requested that no step has applied yet, such as a
    /// watchdog time-out reached through [`Board::tick`]. [`Machine::take_reset`]
    /// reports it.
    pub fn reset(&mut self, kind: Reset) {
        self.apply_reset(kind);
    }

    fn apply_reset(&mut self, kind: Reset) {
        self.reboot_pending = false;
        self.cpu.reset();
        self.board.reset(kind);
        self.reset = Some(kind);
    }

    /// Removes and returns the last reset the machine applied since the previous
    /// call.
    pub fn take_reset(&mut self) -> Option<Reset> {
        self.reset.take()
    }

    /// Steps until the next instruction is at `pc`, or `limit` instructions have run.
    ///
    /// Returns whether `pc` was reached.
    ///
    /// # Errors
    ///
    /// Returns the first [`StepError`].
    pub fn run_to(&mut self, pc: u32, limit: u64) -> Result<bool, StepError> {
        let start = self.cpu.instructions();
        while self.cpu.pc() != pc && self.cpu.instructions() - start < limit {
            self.step()?;
        }
        Ok(self.cpu.pc() == pc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::SystemClock;
    use crate::cpu::{AddressMode, Bus as _, SfrRead};
    use crate::image::{ERASED, FLASH_SIZE};

    #[test]
    fn power_modes_stop_at_the_requesting_instruction() {
        for pcon in [0x01, 0x02] {
            let mut flash = vec![ERASED; FLASH_SIZE].into_boxed_slice();
            // MOV PCON,#pcon ; INC A
            flash[..4].copy_from_slice(&[0x75, crate::cpu::sfr::PCON, pcon, 0x04]);
            let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));
            assert_eq!(
                machine.step(),
                Err(StepError::Fault {
                    step: Step::Instruction {
                        pc: 0,
                        opcode: 0x75,
                    },
                    fault: Fault::UnsupportedPowerMode { pcon },
                })
            );
            assert_eq!(machine.cpu().registers().acc, 0);
        }
    }

    #[test]
    fn movx_at_ri_before_p2_is_written_uses_page_0xff() {
        let mut flash = vec![ERASED; FLASH_SIZE].into_boxed_slice();
        flash[0] = 0xE2; // MOVX A,@R0 with R0 = 0 and MXAX = 0.
        let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));
        assert_eq!(
            machine.step(),
            Err(StepError::Fault {
                step: Step::Instruction {
                    pc: 0,
                    opcode: 0xE2,
                },
                fault: Fault::UnmappedXdata { address: 0xFF00 },
            })
        );
    }

    #[test]
    fn run_to_counts_retired_instructions_across_an_interrupt() {
        let mut flash = vec![ERASED; FLASH_SIZE].into_boxed_slice();
        // MOV IE,#EA|ES0 ; MOV SCON0,#TI ; INC A (interrupted before execution).
        flash[..7].copy_from_slice(&[0x75, 0xA8, 0x90, 0x75, 0x98, 0x02, 0x04]);
        flash[0x23] = 0x00; // NOP in the handler.
        let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));
        assert!(machine.run_to(0x24, 3).expect("interrupt handler runs"));
        assert_eq!(machine.cpu().instructions(), 3);
        assert_eq!(machine.cpu().registers().acc, 0);
    }

    #[test]
    fn software_reset_restarts_the_cpu_and_keeps_internal_ram() {
        let mut flash = vec![ERASED; FLASH_SIZE].into_boxed_slice();
        let program = [
            0x75, 0x81, 0x40, // MOV SP,#0x40
            0x75, 0x30, 0x5A, // MOV 0x30,#0x5A
            0x75, 0x8F, 0x01, // MOV CSREPR,#0x01  (SW_RST)
        ];
        flash[..program.len()].copy_from_slice(&program);
        let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));
        for _ in 0..3 {
            machine.step().expect("steps");
        }
        assert_eq!(machine.take_reset(), Some(Reset::Software));
        assert_eq!(machine.take_reset(), None);
        let registers = machine.cpu().registers();
        assert_eq!(registers.pc, 0);
        assert_eq!(registers.sp, 0x07);
        assert_eq!(registers.mode, AddressMode::Large);
        assert_eq!(machine.cpu().iram()[0x30], 0x5A);
    }

    #[test]
    fn software_reboot_lets_the_next_instruction_run_first() {
        let mut flash = vec![ERASED; FLASH_SIZE].into_boxed_slice();
        let program = [
            0x75, 0x8F, 0x02, // MOV CSREPR,#0x02  (SW_RBT)
            0x75, 0x30, 0x5A, // MOV 0x30,#0x5A  (runs before the reboot)
            0x75, 0x31, 0xA5, // MOV 0x31,#0xA5  (never runs)
        ];
        flash[..program.len()].copy_from_slice(&program);
        let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));
        machine.step().expect("request the reboot");
        assert_eq!(machine.take_reset(), None, "not yet");
        assert_eq!(machine.cpu().pc(), 3);
        machine.step().expect("run the next instruction");
        assert_eq!(machine.take_reset(), Some(Reset::Reboot));
        assert_eq!(machine.cpu().pc(), 0);
        assert_eq!(machine.cpu().iram()[0x30], 0x5A);
        assert_eq!(machine.cpu().iram()[0x31], 0x00);
    }

    #[test]
    fn software_reboot_waits_for_an_instruction_past_an_interrupt_entry() {
        let mut flash = vec![ERASED; FLASH_SIZE].into_boxed_slice();
        let program = [
            0x75, 0x98, 0x02, // MOV SCON0,#TI  (UART0 request, masked)
            0x75, 0xA8, 0x90, // MOV IE,#EA|ES0  (the next instruction still runs)
            0x75, 0x8F, 0x02, // MOV CSREPR,#0x02  (SW_RBT)
            0x75, 0x31, 0xA5, // MOV 0x31,#0xA5  (never runs)
        ];
        flash[..program.len()].copy_from_slice(&program);
        flash[0x23..0x26].copy_from_slice(&[0x75, 0x30, 0x5A]); // MOV 0x30,#0x5A
        let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));
        for _ in 0..3 {
            machine.step().expect("request the reboot");
        }
        assert_eq!(
            machine.step().expect("enter the handler"),
            Step::Interrupt(Interrupt::Uart0)
        );
        assert_eq!(
            machine.take_reset(),
            None,
            "an interrupt entry is not the instruction"
        );
        machine.step().expect("run the handler's first instruction");
        assert_eq!(machine.take_reset(), Some(Reset::Reboot));
        assert_eq!(machine.cpu().iram()[0x30], 0x5A);
        assert_eq!(machine.cpu().iram()[0x31], 0x00);
    }

    /// A watchdog time-out applies at the end of its step even when that step, or
    /// the one before it, requested a software reboot.
    #[test]
    fn a_watchdog_time_out_replaces_a_software_reboot() {
        const SW_RBT: [u8; 3] = [0x75, 0x8F, 0x02]; // MOV CSREPR,#0x02
        const STORE: [u8; 3] = [0x75, 0x30, 0x5A]; // MOV 0x30,#0x5A
        // (instruction after the arming code, expiring instruction)
        let cases = [(SW_RBT, STORE), (STORE, SW_RBT), (SW_RBT, SW_RBT)];
        for (case, (first, second)) in cases.into_iter().enumerate() {
            let mut flash = vec![ERASED; FLASH_SIZE].into_boxed_slice();
            let mut program = vec![
                0x75, 0xEB, 0xAA, // MOV TA,#0xAA
                0x75, 0xEB, 0x55, // MOV TA,#0x55
                0x75, 0xD8, 0x03, // MOV WDCON,#EWT|RWT
            ];
            program.extend(first);
            program.extend(second);
            program.extend([0x75, 0x31, 0xA5]); // MOV 0x31,#0xA5
            flash[..program.len()].copy_from_slice(&program);
            let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));
            machine.step().expect("timed access");
            machine.step().expect("timed access");
            // RWT restarts the count during this step, which then counts its clocks.
            let before = machine.cpu().clocks();
            machine.step().expect("arm the watchdog");
            machine.step().expect("first instruction");
            let counted = machine.cpu().clocks() - before;
            // Leave one clock before the reset, which comes 512 clocks after WDIF.
            let (ckcon, pcon) = (machine.cpu().ckcon(), machine.cpu().pcon());
            machine
                .board_mut()
                .tick((1 << 17) + 511 - counted, ckcon, pcon);
            // The machine applies a board request only when it steps, so ask the
            // board. On this path there is nothing for the check to consume.
            assert_eq!(
                machine.board_mut().take_reset(),
                None,
                "case {case}: not yet"
            );

            machine.step().expect("the expiring instruction");
            assert_eq!(
                machine.take_reset(),
                Some(Reset::Watchdog),
                "case {case}: at the end of the expiring instruction"
            );
            assert_eq!(machine.cpu().pc(), 0, "case {case}");
            assert_eq!(
                machine.board_mut().sfr_read(0xD8, SfrRead::Value) & 0x04,
                0x04,
                "case {case}: WTRF records the watchdog"
            );
            machine.step().expect("restart");
            assert_eq!(machine.take_reset(), None, "case {case}: no late reboot");
            assert_eq!(machine.cpu().iram()[0x31], 0, "case {case}");
        }
    }

    /// An explicit reset drops a watchdog time-out that the board reached through
    /// a direct tick, so the next instruction runs instead of resetting again.
    #[test]
    fn an_explicit_reset_replaces_a_reset_the_board_requested() {
        let expired = || {
            let mut flash = vec![ERASED; FLASH_SIZE].into_boxed_slice();
            let program = [
                0x75, 0xEB, 0xAA, // MOV TA,#0xAA
                0x75, 0xEB, 0x55, // MOV TA,#0x55
                0x75, 0xD8, 0x03, // MOV WDCON,#EWT|RWT
            ];
            flash[..program.len()].copy_from_slice(&program);
            let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));
            for _ in 0..3 {
                machine.step().expect("arm the watchdog");
            }
            // Past the reset, which comes 512 clocks after WDIF.
            let (ckcon, pcon) = (machine.cpu().ckcon(), machine.cpu().pcon());
            machine.board_mut().tick((1 << 17) + 512, ckcon, pcon);
            machine
        };

        let mut untouched = expired();
        untouched.step().expect("the next instruction");
        assert_eq!(
            untouched.take_reset(),
            Some(Reset::Watchdog),
            "the board requested a reset"
        );

        let mut machine = expired();
        machine.reset(Reset::Software);
        assert_eq!(machine.take_reset(), Some(Reset::Software));
        machine.step().expect("the first instruction");
        assert_eq!(machine.take_reset(), None, "no second reset");
        assert_eq!(machine.cpu().pc(), 3);
    }

    /// P2 and IE are among Table 9's "CPU core related" registers, so the watchdog
    /// resets them along with the core.
    #[test]
    fn watchdog_reset_returns_the_movx_page_to_0xff() {
        let mut flash = vec![ERASED; FLASH_SIZE].into_boxed_slice();
        let program = [
            0x20, 0xDA, 0x16, // JB WDCON.2,0x0019 (watchdog restart path)
            0x75, 0xA0, 0x12, // MOV P2,#0x12
            0x78, 0x34, // MOV R0,#0x34
            0x74, 0x56, // MOV A,#0x56
            0xF2, // MOVX @R0,A (store at 0x1234)
            0x75, 0xA8, 0x80, // MOV IE,#EA
            0x75, 0xEB, 0xAA, // MOV TA,#0xAA
            0x75, 0xEB, 0x55, // MOV TA,#0x55
            0x75, 0xD8, 0x03, // MOV WDCON,#EWT|RWT
            0x80, 0xFE, // SJMP $ (wait for the watchdog)
            0x78, 0x34, // MOV R0,#0x34
            0xE2, // MOVX A,@R0 (P2 reads 0xFF again)
        ];
        flash[..program.len()].copy_from_slice(&program);
        let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));

        assert!(
            machine
                .run_to(0x001B, 100_000)
                .expect("reach the load after the watchdog reset"),
            "watchdog restart path did not complete"
        );
        assert_eq!(machine.take_reset(), Some(Reset::Watchdog));
        assert_eq!(machine.cpu().ie(), 0, "IE cleared");
        assert_eq!(machine.board().xram()[0x1234], 0x56, "xDATA kept");
        assert_eq!(
            machine.step(),
            Err(StepError::Fault {
                step: Step::Instruction {
                    pc: 0x001B,
                    opcode: 0xE2,
                },
                fault: Fault::UnmappedXdata { address: 0xFF34 },
            })
        );
    }
}

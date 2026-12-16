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
#[derive(Debug)]
pub struct Machine {
    cpu: Cpu,
    board: Board,
    reset: Option<Reset>,
}

impl Machine {
    /// Attaches a core in its reset state to `board`.
    #[must_use]
    pub fn new(board: Board) -> Self {
        Self {
            cpu: Cpu::new(),
            board,
            reset: None,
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
        if let Some(kind) = self.board.take_reset() {
            self.cpu.reset();
            self.board.reset(kind);
            self.reset = Some(kind);
        }
        match self.board.take_fault() {
            Some(fault) => Err(StepError::Fault { step, fault }),
            None => Ok(step),
        }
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
    use crate::cpu::AddressMode;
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

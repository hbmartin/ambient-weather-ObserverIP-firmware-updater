//! The command-index and data register pair that the TOE (TCIR and TDR, §4.14.1)
//! and the Ethernet MAC (MCIR and MDR, §4.15.1) use to reach their registers.
//!
//! To write a register, software writes its bytes to the data register, LSB first,
//! then writes the register's index to the command register. To read one, it
//! writes the index first, then reads the data register, LSB first. Writing 0xFF to
//! the command register aborts a sequence in progress.

/// The command register value that aborts an access sequence.
pub const ABORT: u8 = 0xFF;

/// The widest register behind either pair: RTSDR and MFA hold eight bytes.
const WIDEST: usize = 8;

/// The data register's state between command register writes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Window {
    pending: Vec<u8>,
    read: [u8; WIDEST],
    read_len: usize,
    cursor: usize,
}

/// What a command register write asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Abort the sequence in progress.
    Abort,
    /// Read the register at `index`: the owner calls [`Window::load`].
    Read {
        /// Register index.
        index: u8,
    },
    /// Write `bytes`, LSB first, to the register at `index`.
    Write {
        /// Register index.
        index: u8,
        /// The bytes written to the data register since the last command.
        bytes: Vec<u8>,
    },
}

impl Window {
    /// Records one data register write.
    pub fn write_data(&mut self, value: u8) {
        self.pending.push(value);
    }

    /// Returns the next byte of the register the last read command loaded, or 0
    /// past its end.
    pub fn read_data(&mut self) -> u8 {
        let byte = if self.cursor < self.read_len {
            self.read[self.cursor]
        } else {
            0
        };
        self.cursor += 1;
        byte
    }

    /// Decodes a command register write.
    pub fn command(&mut self, index: u8) -> Command {
        let bytes = std::mem::take(&mut self.pending);
        if index == ABORT {
            self.read_len = 0;
            self.cursor = 0;
            return Command::Abort;
        }
        if bytes.is_empty() {
            Command::Read { index }
        } else {
            Command::Write { index, bytes }
        }
    }

    /// Supplies the register bytes that the data register returns, LSB first.
    pub fn load(&mut self, bytes: &[u8]) {
        let len = bytes.len().min(WIDEST);
        self.read[..len].copy_from_slice(&bytes[..len]);
        self.read_len = len;
        self.cursor = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_collect_bytes_until_the_command() {
        let mut window = Window::default();
        window.write_data(0x01);
        window.write_data(0x02);
        assert_eq!(
            window.command(0x22),
            Command::Write {
                index: 0x22,
                bytes: vec![0x01, 0x02],
            }
        );
        assert_eq!(window.command(0x22), Command::Read { index: 0x22 });
    }

    #[test]
    fn reads_return_the_loaded_bytes_lsb_first() {
        let mut window = Window::default();
        assert_eq!(window.command(0x10), Command::Read { index: 0x10 });
        window.load(&[0xC0, 0xA8, 0x00, 0x01]);
        let bytes: Vec<u8> = (0..5).map(|_| window.read_data()).collect();
        assert_eq!(bytes, [0xC0, 0xA8, 0x00, 0x01, 0x00]);
    }

    #[test]
    fn abort_drops_pending_bytes() {
        let mut window = Window::default();
        window.write_data(0x42);
        assert_eq!(window.command(ABORT), Command::Abort);
        assert_eq!(window.command(0x00), Command::Read { index: 0x00 });
    }
}

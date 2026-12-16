//! A disassembler for the 1T 80390 in LARGE and FLAT mode, for traces and analysis.
//!
//! Instruction lengths follow the same rules as [`crate::cpu`]: in FLAT mode `AJMP` and
//! `ACALL` carry a 19-bit target in three bytes, and `LJMP`, `LCALL`, and
//! `MOV DPTR,#data` carry 24 bits in four.

use std::fmt;

use crate::cpu::AddressMode;

/// One decoded instruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instruction {
    /// Address of the opcode.
    pub pc: u32,
    /// Encoded bytes.
    pub bytes: Vec<u8>,
    /// Mnemonic and operands, with SFRs named after the AX11015 datasheet.
    pub text: String,
    /// Where a jump, call, or branch goes, when it is known statically.
    pub target: Option<u32>,
}

impl fmt::Display for Instruction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes: Vec<String> = self.bytes.iter().map(|b| format!("{b:02X}")).collect();
        write!(f, "{:06X}  {:<12} {}", self.pc, bytes.join(" "), self.text)
    }
}

/// Names of SFRs whose addresses the AX11015 datasheet v1.09 states.
#[must_use]
pub fn sfr_name(address: u8) -> Option<&'static str> {
    Some(match address {
        0x80 => "P0",
        0x81 => "SP",
        0x82 => "DPL0",
        0x83 => "DPH0",
        0x84 => "DPL1",
        0x85 => "DPH1",
        0x86 => "DPS",
        0x87 => "PCON",
        0x88 => "TCON",
        0x89 => "TMOD",
        0x8A => "TL0",
        0x8B => "TL1",
        0x8C => "TH0",
        0x8D => "TH1",
        0x8E => "CKCON",
        0x8F => "CSREPR",
        0x90 => "P1",
        0x91 => "EIF",
        0x92 => "WTST",
        0x93 => "DPX0",
        0x94 => "SDSTSR",
        0x95 => "DPX1",
        0x96 => "I2CCIR",
        0x97 => "I2CDR",
        0x98 => "SCON0",
        0x99 => "SBUF0",
        0x9A => "DBAR",
        0x9B => "DCIR",
        0x9C => "DDR",
        0x9D => "ACON",
        0x9E => "PISS1R",
        0x9F => "PISS2R",
        0xA0 => "P2",
        0xA1 => "LMSR",
        0xA2 => "LCR",
        0xA3 => "LSR",
        0xA4 => "LDALR",
        0xA5 => "LDAHR",
        0xA6 => "LDCSR",
        0xA7 => "XMRHR",
        0xA8 => "IE",
        0xA9 => "LDLR",
        0xAA => "LDHR",
        0xAB => "DMALR",
        0xAC => "DMAMR",
        0xAD => "DMAHR",
        0xAE => "TCIR",
        0xAF => "TDR",
        0xB0 => "P3",
        0xB1 => "CCAP0L",
        0xB2 => "CCAP1L",
        0xB3 => "CCAP2L",
        0xB4 => "CCAP3L",
        0xB5 => "CCAP4L",
        0xB6 => "MCIR",
        0xB7 => "MDR",
        0xB8 => "IP",
        0xB9 => "CCAP0H",
        0xBA => "CCAP1H",
        0xBB => "CCAP2H",
        0xBC => "CCAP3H",
        0xBD => "CCAP4H",
        0xBE => "EPCR",
        0xBF => "EPDR",
        0xC0 => "SCON1",
        0xC1 => "SBUF1",
        0xC2 => "CMOD",
        0xC3 => "CCON",
        0xC8 => "T2CON",
        0xCA => "RLDL",
        0xCB => "RLDH",
        0xCC => "TL2",
        0xCD => "TH2",
        0xCE => "SPICIR",
        0xCF => "SPIDR",
        0xD0 => "PSW",
        0xD1 => "CCAPM0",
        0xD2 => "CCAPM1",
        0xD3 => "CCAPM2",
        0xD4 => "CCAPM3",
        0xD5 => "CCAPM4",
        0xD6 => "OWCIR",
        0xD7 => "OWDR",
        0xD8 => "WDCON",
        0xE0 => "ACC",
        0xE1 => "HS_RTD",
        0xE2 => "HS_ID",
        0xE3 => "HS_IF",
        0xE4 => "HS_LCR",
        0xE5 => "HS_MCR",
        0xE6 => "HS_LSR",
        0xE7 => "HS_MSR",
        0xE8 => "EIE",
        0xE9 => "STATUS",
        0xEA => "MXAX",
        0xEB => "TA",
        0xF0 => "B",
        0xF8 => "EIP",
        _ => return None,
    })
}

fn direct(address: u8) -> String {
    match sfr_name(address) {
        Some(name) if address >= 0x80 => name.to_owned(),
        _ => format!("{address:#04x}"),
    }
}

fn bit(address: u8) -> String {
    if address < 0x80 {
        format!("{:#04x}.{}", 0x20 + (address >> 3), address & 7)
    } else {
        let sfr = address & 0xF8;
        let name = sfr_name(sfr).map_or_else(|| format!("{sfr:#04x}"), str::to_owned);
        format!("{name}.{}", address & 7)
    }
}

/// Decodes the instruction at `pc`, reading code bytes through `read`.
pub fn decode(mode: AddressMode, pc: u32, mut read: impl FnMut(u32) -> u8) -> Instruction {
    match try_decode(mode, pc, |address| {
        Ok::<_, std::convert::Infallible>(read(address))
    }) {
        Ok(instruction) => instruction,
        Err(never) => match never {},
    }
}

/// Decodes the instruction at `pc` using a fallible program-memory reader.
///
/// # Errors
///
/// Returns the error from the first opcode or operand fetch that fails.
pub fn try_decode<E>(
    mode: AddressMode,
    pc: u32,
    mut read: impl FnMut(u32) -> Result<u8, E>,
) -> Result<Instruction, E> {
    let flat = mode == AddressMode::Flat;
    let mask = if flat { 0xFF_FFFF } else { 0xFFFF };
    let mut bytes = vec![read(pc)?];
    let mut next = |bytes: &mut Vec<u8>| -> Result<u8, E> {
        let offset = u32::try_from(bytes.len()).expect("instructions are short");
        let byte = read(pc.wrapping_add(offset) & mask)?;
        bytes.push(byte);
        Ok(byte)
    };
    let opcode = bytes[0];
    let reg = opcode & 7;
    let ri = opcode & 1;
    let mut target = None;

    let text = match opcode {
        0x00 => "NOP".to_owned(),
        _ if opcode & 0x1F == 0x01 || opcode & 0x1F == 0x11 => {
            let name = if opcode & 0x10 == 0 { "AJMP" } else { "ACALL" };
            let page = u32::from(opcode >> 5);
            let address = if flat {
                let high = u32::from(next(&mut bytes)?);
                let low = u32::from(next(&mut bytes)?);
                let end = pc.wrapping_add(3) & mask;
                (end & 0xF8_0000) | (page << 16) | (high << 8) | low
            } else {
                let low = u32::from(next(&mut bytes)?);
                let end = pc.wrapping_add(2) & mask;
                (end & 0xF800) | (page << 8) | low
            };
            target = Some(address);
            format!("{name} {address:#08x}")
        }
        0x02 | 0x12 => {
            let name = if opcode == 0x02 { "LJMP" } else { "LCALL" };
            let mut address = 0;
            for _ in 0..if flat { 3 } else { 2 } {
                address = (address << 8) | u32::from(next(&mut bytes)?);
            }
            target = Some(address);
            format!("{name} {address:#08x}")
        }
        0x90 => {
            let mut value = 0;
            for _ in 0..if flat { 3 } else { 2 } {
                value = (value << 8) | u32::from(next(&mut bytes)?);
            }
            format!("MOV DPTR,#{value:#08x}")
        }
        0x03 => "RR A".to_owned(),
        0x13 => "RRC A".to_owned(),
        0x23 => "RL A".to_owned(),
        0x33 => "RLC A".to_owned(),
        0x22 => "RET".to_owned(),
        0x32 => "RETI".to_owned(),
        0x73 => "JMP @A+DPTR".to_owned(),
        0x83 => "MOVC A,@A+PC".to_owned(),
        0x84 => "DIV AB".to_owned(),
        0x93 => "MOVC A,@A+DPTR".to_owned(),
        0xA3 => "INC DPTR".to_owned(),
        0xA4 => "MUL AB".to_owned(),
        0xA5 => "DB 0xA5".to_owned(),
        0xB3 => "CPL C".to_owned(),
        0xC3 => "CLR C".to_owned(),
        0xC4 => "SWAP A".to_owned(),
        0xD3 => "SETB C".to_owned(),
        0xD4 => "DA A".to_owned(),
        0xE0 => "MOVX A,@DPTR".to_owned(),
        0xE4 => "CLR A".to_owned(),
        0xF0 => "MOVX @DPTR,A".to_owned(),
        0xF4 => "CPL A".to_owned(),
        0x04 => "INC A".to_owned(),
        0x14 => "DEC A".to_owned(),
        0x10 | 0x20 | 0x30 => {
            let name = ["JBC", "JB", "JNB"][usize::from(opcode >> 4) - 1];
            let b = next(&mut bytes)?;
            let rel = next(&mut bytes)?;
            let address = relative(pc, 3, rel, mask);
            target = Some(address);
            format!("{name} {},{address:#08x}", bit(b))
        }
        0x40 | 0x50 | 0x60 | 0x70 | 0x80 => {
            let name = ["JC", "JNC", "JZ", "JNZ", "SJMP"][usize::from(opcode >> 4) - 4];
            let rel = next(&mut bytes)?;
            let address = relative(pc, 2, rel, mask);
            target = Some(address);
            format!("{name} {address:#08x}")
        }
        0x72 | 0x82 | 0xA0 | 0xB0 | 0xA2 | 0x92 | 0xB2 | 0xC2 | 0xD2 => {
            let b = bit(next(&mut bytes)?);
            match opcode {
                0x72 => format!("ORL C,{b}"),
                0x82 => format!("ANL C,{b}"),
                0xA0 => format!("ORL C,/{b}"),
                0xB0 => format!("ANL C,/{b}"),
                0xA2 => format!("MOV C,{b}"),
                0x92 => format!("MOV {b},C"),
                0xB2 => format!("CPL {b}"),
                0xC2 => format!("CLR {b}"),
                _ => format!("SETB {b}"),
            }
        }
        0x05 | 0x15 => {
            let name = if opcode == 0x05 { "INC" } else { "DEC" };
            format!("{name} {}", direct(next(&mut bytes)?))
        }
        0x06 | 0x07 | 0x16 | 0x17 => {
            let name = if opcode < 0x10 { "INC" } else { "DEC" };
            format!("{name} @R{ri}")
        }
        0x08..=0x0F => format!("INC R{reg}"),
        0x18..=0x1F => format!("DEC R{reg}"),
        0x24..=0x2F | 0x34..=0x3F | 0x44..=0x4F | 0x54..=0x5F | 0x64..=0x6F | 0x94..=0x9F => {
            let name = match opcode >> 4 {
                0x2 => "ADD",
                0x3 => "ADDC",
                0x4 => "ORL",
                0x5 => "ANL",
                0x6 => "XRL",
                _ => "SUBB",
            };
            format!("{name} A,{}", source(opcode, || next(&mut bytes))?)
        }
        0x42 | 0x52 | 0x62 => {
            let name = ["ORL", "ANL", "XRL"][usize::from(opcode >> 4) - 4];
            format!("{name} {},A", direct(next(&mut bytes)?))
        }
        0x43 | 0x53 | 0x63 => {
            let name = ["ORL", "ANL", "XRL"][usize::from(opcode >> 4) - 4];
            let d = direct(next(&mut bytes)?);
            format!("{name} {d},#{:#04x}", next(&mut bytes)?)
        }
        0x74 => format!("MOV A,#{:#04x}", next(&mut bytes)?),
        0x75 => {
            let d = direct(next(&mut bytes)?);
            format!("MOV {d},#{:#04x}", next(&mut bytes)?)
        }
        0x76 | 0x77 => format!("MOV @R{ri},#{:#04x}", next(&mut bytes)?),
        0x78..=0x7F => format!("MOV R{reg},#{:#04x}", next(&mut bytes)?),
        0x85 => {
            let source = direct(next(&mut bytes)?);
            format!("MOV {},{source}", direct(next(&mut bytes)?))
        }
        0x86 | 0x87 => format!("MOV {},@R{ri}", direct(next(&mut bytes)?)),
        0x88..=0x8F => format!("MOV {},R{reg}", direct(next(&mut bytes)?)),
        0xA6 | 0xA7 => format!("MOV @R{ri},{}", direct(next(&mut bytes)?)),
        0xA8..=0xAF => format!("MOV R{reg},{}", direct(next(&mut bytes)?)),
        0xB4..=0xBF => {
            let first = match opcode {
                0xB4 | 0xB5 => "A".to_owned(),
                0xB6 | 0xB7 => format!("@R{ri}"),
                _ => format!("R{reg}"),
            };
            let second = if opcode == 0xB5 {
                direct(next(&mut bytes)?)
            } else {
                format!("#{:#04x}", next(&mut bytes)?)
            };
            let rel = next(&mut bytes)?;
            let address = relative(pc, 3, rel, mask);
            target = Some(address);
            format!("CJNE {first},{second},{address:#08x}")
        }
        0xC0 => format!("PUSH {}", direct(next(&mut bytes)?)),
        0xD0 => format!("POP {}", direct(next(&mut bytes)?)),
        0xC5 => format!("XCH A,{}", direct(next(&mut bytes)?)),
        0xC6 | 0xC7 => format!("XCH A,@R{ri}"),
        0xC8..=0xCF => format!("XCH A,R{reg}"),
        0xD5 => {
            let d = direct(next(&mut bytes)?);
            let rel = next(&mut bytes)?;
            let address = relative(pc, 3, rel, mask);
            target = Some(address);
            format!("DJNZ {d},{address:#08x}")
        }
        0xD6 | 0xD7 => format!("XCHD A,@R{ri}"),
        0xD8..=0xDF => {
            let rel = next(&mut bytes)?;
            let address = relative(pc, 2, rel, mask);
            target = Some(address);
            format!("DJNZ R{reg},{address:#08x}")
        }
        0xE2 | 0xE3 => format!("MOVX A,@R{ri}"),
        0xE5 => format!("MOV A,{}", direct(next(&mut bytes)?)),
        0xE6 | 0xE7 => format!("MOV A,@R{ri}"),
        0xE8..=0xEF => format!("MOV A,R{reg}"),
        0xF2 | 0xF3 => format!("MOVX @R{ri},A"),
        0xF5 => format!("MOV {},A", direct(next(&mut bytes)?)),
        0xF6 | 0xF7 => format!("MOV @R{ri},A"),
        0xF8..=0xFF => format!("MOV R{reg},A"),
        _ => unreachable!("every opcode is covered above: {opcode:#04x}"),
    };
    Ok(Instruction {
        pc,
        bytes,
        text,
        target,
    })
}

/// The source operand of the arithmetic and logic rows `0x24–0x9F`.
fn source<E>(opcode: u8, next: impl FnOnce() -> Result<u8, E>) -> Result<String, E> {
    Ok(match opcode & 0x0F {
        0x4 => format!("#{:#04x}", next()?),
        0x5 => direct(next()?),
        0x6 | 0x7 => format!("@R{}", opcode & 1),
        _ => format!("R{}", opcode & 7),
    })
}

fn relative(pc: u32, len: u32, rel: u8, mask: u32) -> u32 {
    let offset = i32::from(rel.cast_signed());
    pc.wrapping_add(len).wrapping_add_signed(offset) & mask
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_bytes(mode: AddressMode, pc: u32, bytes: &[u8]) -> Instruction {
        decode(mode, pc, |address| {
            bytes[usize::try_from(address - pc).expect("in range")]
        })
    }

    #[test]
    fn flat_mode_widens_jumps_and_dptr_loads() {
        let ljmp = decode_bytes(AddressMode::Flat, 0x601F, &[0x02, 0x00, 0x9A, 0x52]);
        assert_eq!(ljmp.text, "LJMP 0x009a52");
        assert_eq!(ljmp.target, Some(0x9A52));
        let mov = decode_bytes(AddressMode::Flat, 0, &[0x90, 0x01, 0x23, 0x45]);
        assert_eq!(
            (mov.bytes.len(), mov.text.as_str()),
            (4, "MOV DPTR,#0x012345")
        );
        let acall = decode_bytes(AddressMode::Flat, 0x03_FFF0, &[0xB1, 0x12, 0x34]);
        assert_eq!(acall.target, Some(0x05_1234));
    }

    #[test]
    fn large_mode_uses_the_classic_lengths() {
        let ljmp = decode_bytes(AddressMode::Large, 0, &[0x02, 0x12, 0x34]);
        assert_eq!((ljmp.bytes.len(), ljmp.target), (3, Some(0x1234)));
        let ajmp = decode_bytes(AddressMode::Large, 0x1234, &[0x61, 0x45]);
        assert_eq!(ajmp.target, Some(0x1345));
    }

    #[test]
    fn operands_name_sfrs_and_bits() {
        let mov = decode_bytes(AddressMode::Flat, 0, &[0x85, 0x99, 0xE0]);
        assert_eq!(mov.text, "MOV ACC,SBUF0");
        let jnb = decode_bytes(AddressMode::Flat, 0x10, &[0x30, 0x99, 0xFD]);
        assert_eq!(jnb.text, "JNB SCON0.1,0x000010");
        let setb = decode_bytes(AddressMode::Flat, 0, &[0xD2, 0x0B]);
        assert_eq!(setb.text, "SETB 0x21.3");
        let cjne = decode_bytes(AddressMode::Flat, 0x100, &[0xB5, 0xF0, 0x00]);
        assert_eq!(cjne.text, "CJNE A,B,0x000103");
    }

    #[test]
    fn every_opcode_decodes() {
        for opcode in 0..=u8::MAX {
            let instruction = decode_bytes(AddressMode::Flat, 0, &[opcode, 0, 0, 0]);
            assert!(!instruction.text.is_empty(), "{opcode:#04x}");
        }
    }
}

//! Differential test of the CPU core against µCsim's DS390F model in FLAT mode.
//!
//! Seeded random straight-line programs exercise the ALU, data moves, bit operations,
//! the stack, `MOVX`, `MOVC`, conditional branches, and 24-bit calls. Every step is
//! compared, then internal RAM and a window of external RAM.
//!
//! Run with `cargo test -p observerip-sim --test ucsim_differential -- --ignored`.

mod support;

use observerip_sim::cpu::{AddressMode, Cpu, Step};

use support::{FlatBus, Rng};

// µCsim 0.9.9's DS390F wraps instruction fetch at 64 KB, so programs stay below it.
const BASE: u32 = 0x1000;
const SUBROUTINE: u32 = 0xF000;
const CHUNKS: usize = 400;
const SEEDS: u64 = 40;
const MAX_DEPTH: usize = 16;

const CORE_SFRS: [u8; 6] = [0xE0, 0xF0, 0xD0, 0x82, 0x83, 0x93];
const BIT_SFRS: [u8; 3] = [0xE0, 0xF0, 0xD0];

fn direct(rng: &mut Rng) -> u8 {
    if rng.below(5) == 0 {
        rng.pick(&CORE_SFRS)
    } else {
        rng.byte() & 0x7F
    }
}

fn bit(rng: &mut Rng) -> u8 {
    if rng.below(4) == 0 {
        rng.pick(&BIT_SFRS) | (rng.byte() & 7)
    } else {
        rng.byte() & 0x7F
    }
}

/// A two-byte instruction that a preceding branch can skip.
fn filler(rng: &mut Rng) -> [u8; 2] {
    [rng.pick(&[0x74, 0x24, 0x44, 0x64]), rng.byte()]
}

#[expect(
    clippy::too_many_lines,
    reason = "one arm per instruction family keeps the generator readable"
)]
fn generate(rng: &mut Rng) -> Vec<u8> {
    let mut code = Vec::new();
    // µCsim stops on SP wrap-around, so pushes and pops stay balanced and shallow.
    let mut depth = 0_usize;
    for _ in 0..CHUNKS {
        let address = BASE + u32::try_from(code.len()).expect("programs are small");
        match rng.below(18) {
            0 => {
                let op = rng.pick(&[0x20, 0x30, 0x40, 0x50, 0x60, 0x90]);
                match rng.below(4) {
                    0 => code.extend([op | 0x04, rng.byte()]),
                    1 => code.extend([op | 0x05, direct(rng)]),
                    2 => code.push(op | 0x06 | (rng.byte() & 1)),
                    _ => code.push(op | 0x08 | (rng.byte() & 7)),
                }
            }
            1 => {
                let op = rng.pick(&[0x42, 0x52, 0x62]);
                if rng.below(2) == 0 {
                    code.extend([op, direct(rng)]);
                } else {
                    code.extend([op + 1, direct(rng), rng.byte()]);
                }
            }
            2 => match rng.below(9) {
                0 => code.extend([0x74, rng.byte()]),
                1 => code.extend([0x75, direct(rng), rng.byte()]),
                2 => code.extend([0x76 | (rng.byte() & 1), rng.byte()]),
                3 => code.extend([0x78 | (rng.byte() & 7), rng.byte()]),
                4 => code.extend([0x85, direct(rng), direct(rng)]),
                5 => code.extend([0x86 | (rng.byte() & 1), direct(rng)]),
                6 => code.extend([0x88 | (rng.byte() & 7), direct(rng)]),
                7 => code.extend([0xA6 | (rng.byte() & 1), direct(rng)]),
                _ => code.extend([0xA8 | (rng.byte() & 7), direct(rng)]),
            },
            3 => match rng.below(6) {
                0 => code.extend([0xE5, direct(rng)]),
                1 => code.push(0xE6 | (rng.byte() & 1)),
                2 => code.push(0xE8 | (rng.byte() & 7)),
                3 => code.extend([0xF5, direct(rng)]),
                4 => code.push(0xF6 | (rng.byte() & 1)),
                _ => code.push(0xF8 | (rng.byte() & 7)),
            },
            4 => match rng.below(6) {
                0 => code.push(rng.pick(&[0x04, 0x14])),
                1 => code.extend([rng.pick(&[0x05, 0x15]), direct(rng)]),
                2 => code.push(rng.pick(&[0x06, 0x16]) | (rng.byte() & 1)),
                _ => code.push(rng.pick(&[0x08, 0x18]) | (rng.byte() & 7)),
            },
            5 => code.push(rng.pick(&[
                0x03, 0x13, 0x23, 0x33, 0xC4, 0xE4, 0xF4, 0xD4, 0xA4, 0xC3, 0xD3, 0xB3,
            ])),
            6 => code.extend([0x75, 0xF0, rng.byte().max(1), 0x84]),
            7 => match rng.below(4) {
                0 => code.extend([0xC5, direct(rng)]),
                1 => code.push(0xC6 | (rng.byte() & 1)),
                2 => code.push(0xC8 | (rng.byte() & 7)),
                _ => code.push(0xD6 | (rng.byte() & 1)),
            },
            8 => {
                let op = rng.pick(&[0xC2, 0xD2, 0xB2, 0xA2, 0x92, 0x72, 0x82, 0xA0, 0xB0]);
                code.extend([op, bit(rng)]);
            }
            9 => {
                let pop = depth == MAX_DEPTH || (depth > 0 && rng.below(2) == 0);
                if pop {
                    depth -= 1;
                } else {
                    depth += 1;
                }
                code.extend([if pop { 0xD0 } else { 0xC0 }, direct(rng)]);
            }
            10 => {
                code.extend([rng.pick(&[0x40, 0x50, 0x60, 0x70, 0x80]), 0x02]);
                code.extend(filler(rng));
            }
            11 => {
                code.extend([rng.pick(&[0x10, 0x20, 0x30]), bit(rng), 0x02]);
                code.extend(filler(rng));
            }
            12 => {
                match rng.below(5) {
                    0 => code.extend([0xB4, rng.byte(), 0x02]),
                    1 => code.extend([0xB5, direct(rng), 0x02]),
                    2 => code.extend([0xB6 | (rng.byte() & 1), rng.byte(), 0x02]),
                    3 => code.extend([0xB8 | (rng.byte() & 7), rng.byte(), 0x02]),
                    _ => code.extend([0xD5, direct(rng), 0x02]),
                }
                code.extend(filler(rng));
            }
            13 => {
                code.extend([0xD8 | (rng.byte() & 7), 0x02]);
                code.extend(filler(rng));
            }
            14 => {
                if rng.below(2) == 0 {
                    code.extend([0x12, 0x00, 0xF0, 0x00]);
                } else {
                    // FLAT ACALL 0x00F000: page bits 18:16 = 0b000.
                    code.extend([0x11, 0xF0, 0x00]);
                }
            }
            15 => {
                let target = address + 4 + 2;
                let [low, high, ext, _] = target.to_le_bytes();
                code.extend([0x02, ext, high, low]);
                code.extend(filler(rng));
            }
            16 => {
                code.extend([0x90, 0x00, 0x00, rng.byte()]);
                code.push(rng.pick(&[0xE0, 0xF0]));
            }
            _ => match rng.below(4) {
                0 => code.extend([0x90, rng.byte(), rng.byte(), rng.byte(), 0xA3]),
                1 => code.extend([0x90, 0x00, 0x10 | (rng.byte() & 0x0F), rng.byte(), 0x93]),
                2 => code.push(0x83),
                _ => code.push(0xA3),
            },
        }
    }
    code.extend([0x80, 0xFE]);
    code
}

fn check_seed(seed: u64) {
    let mut rng = Rng::new(seed);
    let program = generate(&mut rng);
    let end = BASE + u32::try_from(program.len() - 2).expect("programs are small");

    let mut bus = FlatBus::new(BASE, &program);
    bus.code.insert(SUBROUTINE, 0x22);
    let mut cpu = Cpu::new();
    cpu.set_mode(AddressMode::Flat);
    cpu.set_pc(BASE);
    let mut ours = Vec::new();
    let mut executed = Vec::new();
    while cpu.pc() != end {
        let step = cpu.step(&mut bus).expect("generated opcodes are defined");
        let Step::Instruction { pc, .. } = step else {
            panic!("seed {seed}: unexpected {step:?}");
        };
        let offset = usize::try_from(pc - BASE).unwrap_or(0);
        executed.push((pc, program.get(offset..offset + 4).unwrap_or(&[]).to_vec()));
        ours.push(cpu.registers());
        assert!(
            ours.len() < 10_000,
            "seed {seed}: program does not terminate"
        );
    }

    let dir = support::scratch_dir("diff");
    let hex = dir.join("program.hex");
    let mut image = vec![0; usize::try_from(SUBROUTINE - BASE + 1).expect("small")];
    image[..program.len()].copy_from_slice(&program);
    *image.last_mut().expect("image is not empty") = 0x22;
    support::write_ihex(&hex, BASE, &image);

    // A first command lets µCsim finish loading before `pc` takes effect.
    let mut commands = format!("pc {BASE:#x}\n");
    for _ in 0..ours.len() {
        commands.push_str("step\n");
    }
    commands.push_str(&support::dump_commands("IRAM", "iram", 0, 0xFF));
    commands.push_str(&support::dump_commands("XRAM", "xram", 0, 0xFF));
    let output = support::run_ucsim(&hex, &commands);
    std::fs::write(dir.join("ucsim.out"), &output).expect("scratch directory is writable");
    let theirs = support::parse_steps(&output);
    assert_eq!(theirs.len(), ours.len(), "seed {seed}: step count");

    for (index, (expected, actual)) in theirs.iter().zip(&ours).enumerate() {
        assert!(
            expected.matches(actual),
            "seed {seed}, step {index} at {:#x} (bytes {:02x?}):\n µCsim {expected:x?}\n  ours {actual}",
            executed[index].0,
            executed[index].1,
        );
    }

    let memory = support::parse_dump(&output, "IRAM");
    for address in 0..=0xFF_u8 {
        let expected = memory.get(&u32::from(address)).copied();
        assert_eq!(
            expected,
            Some(cpu.iram()[usize::from(address)]),
            "seed {seed}: IRAM {address:#04x}"
        );
    }
    let xram = support::parse_dump(&output, "XRAM");
    for address in 0..=0xFF_u32 {
        assert_eq!(
            xram.get(&address).copied(),
            Some(bus.xdata.get(&address).copied().unwrap_or(0)),
            "seed {seed}: XRAM {address:#04x}"
        );
    }
    std::fs::remove_dir_all(dir).ok();
}

#[test]
#[ignore = "requires ucsim_51 from SDCC"]
fn random_programs_match_ucsim_ds390f() {
    for seed in 1..=SEEDS {
        check_seed(seed);
    }
}

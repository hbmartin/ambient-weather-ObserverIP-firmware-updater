//! Lockstep comparison of the stock firmware's startup code with µCsim's DS390F model.
//!
//! Both engines start at the image's FLAT reset jump and run to the jump into the main
//! program at `0x009A81` (see `docs/ObserverIP-uCsim-POC.md`). Every step's registers
//! must match, then all internal RAM and xDATA, and finally our core must take the
//! jump to `0x02D8EC` that µCsim cannot fetch.
//!
//! Requires `ucsim_51` from SDCC and `OBSERVERIP_FIRMWARE` naming the stock 4.6.2 image:
//!
//! ```text
//! OBSERVERIP_FIRMWARE=/path/to/WH26x2_v4.6.2_0xB064B0E2.bin \
//!     cargo test -p observerip-sim --test ucsim_lockstep -- --ignored
//! ```

mod support;

use std::env;
use std::path::PathBuf;

use observerip_sim::board::{Board, SystemClock, XRAM_SIZE};
use observerip_sim::cpu::AddressMode;
use observerip_sim::image::{ENTRY_ADDRESS, FirmwareImage, LOAD_ADDRESS};
use observerip_sim::machine::Machine;

/// CRC-32 in the stock 4.6.2 file name.
const FIRMWARE_CRC: u32 = 0xB064_B0E2;
/// The `LJMP 0x02D8EC` into the main program.
const HANDOFF: u32 = 0x00_9A81;
const MAIN_PROGRAM: u32 = 0x02_D8EC;
/// Instructions executed before reaching [`HANDOFF`].
///
/// The POC reports µCsim's `Inst= 169358` at a breakpoint on [`HANDOFF`]; µCsim counts
/// the breakpoint hit itself as an instruction (one `LJMP` to a breakpoint reports
/// `Inst= 2`), so the executed count is one less.
const HANDOFF_INSTRUCTIONS: usize = 169_357;
/// µCsim 0.9.9's DS390F maps ROM only below this address.
const UCSIM_ROM_END: u32 = 0x02_0000;

fn firmware() -> FirmwareImage {
    let path = env::var_os("OBSERVERIP_FIRMWARE")
        .map(PathBuf::from)
        .expect("set OBSERVERIP_FIRMWARE to the stock 4.6.2 image");
    let image = FirmwareImage::load(&path).expect("firmware image loads");
    assert_eq!(
        image.crc32(),
        FIRMWARE_CRC,
        "{} is not the stock 4.6.2 image",
        path.display()
    );
    image
}

#[test]
#[ignore = "requires ucsim_51 and OBSERVERIP_FIRMWARE"]
fn startup_matches_ucsim_through_the_main_program_handoff() {
    let image = firmware();
    let mut machine = Machine::new(Board::new(image.flash_contents(&[]), SystemClock::Mhz100));
    machine.cpu_mut().set_mode(AddressMode::Flat);
    machine.cpu_mut().set_pc(ENTRY_ADDRESS);
    let mut ours = Vec::with_capacity(HANDOFF_INSTRUCTIONS);
    while machine.cpu().pc() != HANDOFF {
        let pc = machine.cpu().pc();
        machine
            .step()
            .unwrap_or_else(|error| panic!("step {} at {pc:#08x}: {error}", ours.len()));
        ours.push((pc, machine.cpu().registers()));
        assert!(
            ours.len() <= 2 * HANDOFF_INSTRUCTIONS,
            "startup did not reach {HANDOFF:#x}"
        );
    }

    let dir = support::scratch_dir("lockstep");
    let hex = dir.join("prefix.hex");
    let prefix_len = usize::try_from(UCSIM_ROM_END - LOAD_ADDRESS).expect("small");
    let prefix = image
        .slice_at(LOAD_ADDRESS, prefix_len)
        .expect("the image extends past µCsim's ROM");
    support::write_ihex(&hex, LOAD_ADDRESS, prefix);
    let mut commands = format!("pc {ENTRY_ADDRESS:#x}\n");
    commands.push_str(&"step\n".repeat(ours.len()));
    commands.push_str(&support::dump_commands("IRAM", "iram", 0, 0xFF));
    let xram_end = u32::try_from(XRAM_SIZE - 1).expect("small");
    commands.push_str(&support::dump_commands("XRAM", "xram", 0, xram_end));
    let output = support::run_ucsim(&hex, &commands);
    let theirs = support::parse_steps(&output);

    for (index, (expected, (pc, actual))) in theirs.iter().zip(&ours).enumerate() {
        assert!(
            expected.matches(actual),
            "step {index} at {pc:#08x}:\n µCsim {expected:x?}\n  ours {actual}"
        );
    }
    assert_eq!(theirs.len(), ours.len(), "µCsim step count");
    assert_eq!(
        ours.len(),
        HANDOFF_INSTRUCTIONS,
        "instructions to the handoff"
    );

    let iram = support::parse_dump(&output, "IRAM");
    for (address, &byte) in (0..).zip(machine.cpu().iram()) {
        assert_eq!(iram.get(&address), Some(&byte), "IRAM {address:#04x}");
    }
    let xram = support::parse_dump(&output, "XRAM");
    for (address, &byte) in (0..).zip(machine.board().xram()) {
        assert_eq!(xram.get(&address), Some(&byte), "xDATA {address:#06x}");
    }

    machine.step().expect("the handoff jump executes");
    assert_eq!(machine.cpu().pc(), MAIN_PROGRAM);
    std::fs::remove_dir_all(dir).ok();
}

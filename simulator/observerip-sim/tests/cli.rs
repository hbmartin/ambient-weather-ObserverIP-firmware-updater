//! Offline CLI regressions using small, synthetic flash and boot images.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

use observerip_sim::image::{ERASED, FLASH_SIZE, LOAD_ADDRESS};

#[path = "support/scratch.rs"]
mod scratch;
use scratch::ScratchDir;

fn sim() -> Command {
    Command::new(env!("CARGO_BIN_EXE_observerip-sim"))
}

fn diag(command: &mut Command) -> (Output, String) {
    let output = command.output().expect("run simulator");
    let diagnostics = String::from_utf8(output.stderr.clone()).expect("read diagnostics");
    (output, diagnostics)
}

fn firmware(directory: &ScratchDir, len: usize) -> PathBuf {
    let mut bytes = vec![ERASED; len];
    bytes[..4].copy_from_slice(b"ASIX");
    bytes[8..12].copy_from_slice(&0x20_u32.to_be_bytes());
    bytes[12..16].copy_from_slice(&u32::try_from(len).expect("small").to_be_bytes());
    bytes[len - 1] = 0x02; // LJMP needs three operand bytes in FLAT mode.
    let path = directory.path().join("fixture.bin");
    fs::write(&path, bytes).expect("write synthetic firmware");
    path
}

#[test]
fn flash_states_with_neighboring_names_remain_independent_and_private() {
    let directory = ScratchDir::new("state-path");
    let firmware = firmware(&directory, 0x30);
    let state = directory.path().join("module.flash");
    let neighbor = directory.path().join("module.flash.tmp");
    let create_state = |path: &std::path::Path| {
        let (output, diagnostics) = diag(
            sim()
                .arg("run")
                .arg(&firmware)
                .arg("--flash-state")
                .arg(path)
                .args(["--max-instructions", "0"]),
        );
        assert!(output.status.success(), "{diagnostics}");
    };
    create_state(&neighbor);
    let mut previous = fs::read(&neighbor).expect("read neighboring state");
    assert_eq!(previous.len(), FLASH_SIZE);
    previous[FLASH_SIZE - 1] = 0x42;
    fs::write(&neighbor, &previous).expect("give neighboring state distinct contents");
    create_state(&state);
    assert_eq!(fs::read(&neighbor).expect("neighbor remains"), previous);
    #[cfg(unix)]
    fs::set_permissions(&state, fs::Permissions::from_mode(0o600))
        .expect("restrict existing state");
    let (output, diagnostics) = diag(
        sim()
            .args(["run", "--flash-state"])
            .arg(&state)
            .args(["--max-instructions", "0"]),
    );
    assert!(output.status.success(), "{diagnostics}");
    assert_eq!(fs::read(&neighbor).expect("neighbor remains"), previous);
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&state).expect("state").permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn disassembly_rejects_unmapped_opcodes_and_operands() {
    let directory = ScratchDir::new("disassembly");
    let firmware = firmware(
        &directory,
        FLASH_SIZE - usize::try_from(LOAD_ADDRESS).expect("small"),
    );
    for address in ["0x080000", "0x07FFFF"] {
        let (output, diagnostics) = diag(sim().arg("dis").arg(&firmware).args([address, "1"]));
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(
            diagnostics.contains("unmapped program address 0x080000"),
            "{diagnostics}"
        );
    }
}

#[test]
fn trace_and_budget_distinguish_interrupts_from_retired_instructions() {
    let directory = ScratchDir::new("interrupt");
    let firmware = firmware(&directory, 0x30);
    let boot = directory.path().join("loader.bin");
    let mut program = vec![0; 0x25];
    // MOV IE,#EA|ES0 ; MOV SCON0,#TI ; MOV A,#0x42 (interrupted at 0x000006).
    program[..8].copy_from_slice(&[0x75, 0xA8, 0x90, 0x75, 0x98, 0x02, 0x74, 0x42]);
    fs::write(&boot, program).expect("write boot fixture");

    let (output, diagnostics) = diag(
        sim()
            .arg("run")
            .arg(&firmware)
            .arg("--boot-image")
            .arg(&boot)
            .args(["--max-instructions", "3", "--trace", "4"]),
    );
    assert!(output.status.success(), "{diagnostics}");
    assert!(
        diagnostics.contains("000006  interrupt Uart0 -> 0x000023"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("000023  00"), "{diagnostics}");
    assert!(diagnostics.contains("3 instructions,"), "{diagnostics}");
    assert!(!diagnostics.contains("MOV A,#0x42"), "{diagnostics}");
}

#[test]
fn trace_keeps_the_executed_bytes_after_a_flash_remap() {
    let directory = ScratchDir::new("remap");
    let firmware = firmware(&directory, 0x30);
    let boot = directory.path().join("loader.bin");
    let mut program = vec![0; 0x4003];
    program[..3].copy_from_slice(&[0x02, 0x40, 0x00]); // LARGE LJMP 0x4000
    program[0x4000..].copy_from_slice(&[0x75, 0x8F, 0x04]); // MOV CSREPR,#FARM
    fs::write(&boot, program).expect("write boot fixture");

    let (output, diagnostics) = diag(
        sim()
            .arg("run")
            .arg(&firmware)
            .arg("--boot-image")
            .arg(&boot)
            .args(["--max-instructions", "2", "--trace", "2"]),
    );
    assert!(output.status.success(), "{diagnostics}");
    assert!(diagnostics.contains("004000  75 8F 04"), "{diagnostics}");
    assert!(diagnostics.contains("MOV CSREPR,#0x04"), "{diagnostics}");
}

#[test]
fn trace_includes_the_instruction_that_faulted() {
    let directory = ScratchDir::new("fault-trace");
    let firmware = firmware(&directory, 0x30);
    let boot = directory.path().join("loader.bin");
    // MOV A,#0x01 ; MOV 0xB1,#0x42 (an unmodeled SFR, so the write faults).
    fs::write(&boot, [0x74, 0x01, 0x75, 0xB1, 0x42]).expect("write boot fixture");

    let (output, diagnostics) = diag(
        sim()
            .arg("run")
            .arg(&firmware)
            .arg("--boot-image")
            .arg(&boot)
            .args(["--trace", "4"]),
    );
    assert!(!output.status.success(), "{diagnostics}");
    assert!(diagnostics.contains("000002  75 B1 42"), "{diagnostics}");
    assert!(
        diagnostics.contains("instruction at 0x000002: unmodeled SFR write 0xb1"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains("2 instructions,"), "{diagnostics}");
}

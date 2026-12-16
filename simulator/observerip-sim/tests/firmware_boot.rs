//! Boots the stock 4.6.2 image with the synthetic boot shim and persists its flash
//! through the simulator CLI. Requires OBSERVERIP_FIRMWARE naming the vendor image.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use observerip_sim::board::{Board, Reset, SystemClock};
use observerip_sim::boot::{BootRegion, CONFIG_SECTOR};
use observerip_sim::cpu::{Bus, SfrRead};
use observerip_sim::image::{ERASED, FLASH_SIZE, FirmwareImage, LOAD_ADDRESS};
use observerip_sim::machine::Machine;

#[path = "support/scratch.rs"]
mod scratch;
use scratch::ScratchDir;

/// CRC-32 in the stock 4.6.2 file name.
const FIRMWARE_CRC: u32 = 0xB064_B0E2;
/// The 4.6.2 main loop's backwards AJMP and its target.
const LOOP_BACK_EDGE: u32 = 0x02_DD4E;
const LOOP_START: u32 = 0x02_DA80;
const BOOT_LIMIT: u64 = 100_000_000;
const WDCON: u8 = 0xD8;
const WDCON_EWT: u8 = 0x02;
const WDCON_WTRF: u8 = 0x04;

fn firmware() -> (PathBuf, FirmwareImage) {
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
    (path, image)
}

fn sim() -> Command {
    Command::new(env!("CARGO_BIN_EXE_observerip-sim"))
}

fn successful_cli(command: &mut Command) -> Output {
    let output = command.output().expect("run simulator");
    assert!(
        output.status.success(),
        "{command:?} stopped: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn verify_boot(output: &Output, clock: &str, cold: bool) {
    let console = String::from_utf8_lossy(&output.stdout);
    for marker in [
        "UART-0 init ok.",
        "WH2600 Firmware-Version 4.6.2",
        "Failed to get IP address!",
        "HTTP init ok.",
        "DNS Initial OK!",
        "init_parameter_rf31 OK!",
    ] {
        assert!(
            console.contains(marker),
            "{clock} MHz, cold={cold}: missing {marker:?}"
        );
    }
    assert!(
        !console.contains("Failed to program"),
        "{clock} MHz: configuration store failed"
    );
    assert_eq!(
        console.contains("Invalid configuration data!"),
        cold,
        "{clock} MHz: only the first boot should reject the configuration",
    );

    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostics
            .lines()
            .any(|line| line.starts_with("100000000 instructions,")),
        "{clock} MHz missed the retired-instruction limit: {diagnostics}"
    );
}

#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn boots_to_the_main_loop_and_keeps_its_configuration() {
    let (path, image) = firmware();
    let mut machine = Machine::new(Board::new(
        image.flash_contents(&BootRegion::Synthetic.bytes()),
        SystemClock::Mhz100,
    ));
    assert!(
        machine
            .run_to(LOOP_BACK_EDGE, BOOT_LIMIT)
            .expect("the firmware reaches its loop"),
        "firmware did not reach the main loop's back edge",
    );
    machine.step().expect("take the main loop's back edge");
    assert_eq!(machine.cpu().pc(), LOOP_START);

    let interrupt = successful_cli(
        sim()
            .arg("run")
            .arg(&path)
            .args(["--break", "0x23", "--trace", "4"]),
    );
    let diagnostics = String::from_utf8_lossy(&interrupt.stderr);
    assert!(
        diagnostics.contains("interrupt Uart0 -> 0x000023"),
        "{diagnostics}"
    );
    assert!(
        diagnostics.contains("breakpoint at 0x000023"),
        "{diagnostics}"
    );

    let directory = ScratchDir::new("firmware-boot");
    let config_start = usize::try_from(CONFIG_SECTOR.start).expect("small");
    let config_end = usize::try_from(CONFIG_SECTOR.end).expect("small");
    let load = usize::try_from(LOAD_ADDRESS).expect("small");
    for clock in ["25", "50", "100"] {
        let state = directory.path().join(format!("module-{clock}.flash"));
        let cold = successful_cli(
            sim()
                .arg("run")
                .arg(&path)
                .args(["--clock-mhz", clock])
                .arg("--flash-state")
                .arg(&state),
        );
        verify_boot(&cold, clock, true);
        let first = fs::read(&state).expect("first boot saved its flash state");
        assert_eq!(first.len(), FLASH_SIZE, "{clock} MHz");
        assert_ne!(
            first[config_start..config_start + 4],
            [ERASED; 4],
            "{clock} MHz: blank SA1"
        );
        assert!(
            first[load..load + image.bytes().len()] == *image.bytes(),
            "{clock} MHz: first boot changed the runtime image",
        );

        let warm = successful_cli(
            sim()
                .arg("run")
                .args(["--clock-mhz", clock])
                .arg("--flash-state")
                .arg(&state),
        );
        verify_boot(&warm, clock, false);
        let second = fs::read(&state).expect("second boot saved its flash state");
        assert_eq!(second.len(), FLASH_SIZE, "{clock} MHz");
        assert!(
            second[config_start..config_end] == first[config_start..config_end],
            "{clock} MHz: second boot changed its configuration",
        );
        assert!(
            second[load..load + image.bytes().len()] == *image.bytes(),
            "{clock} MHz: second boot changed the runtime image",
        );
    }
}

/// After a watchdog reset the shim turns off the watchdog reset, the image reaches
/// its WTRF check, requests one software reboot and clears WTRF, then boots normally
/// and arms the watchdog again.
#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn recovers_from_a_watchdog_reset_with_one_software_reboot() {
    let (_, image) = firmware();
    for clock in [SystemClock::Mhz25, SystemClock::Mhz100] {
        let mut machine = Machine::new(Board::new(
            image.flash_contents(&BootRegion::Synthetic.bytes()),
            clock,
        ));
        assert!(
            machine
                .run_to(LOOP_BACK_EDGE, BOOT_LIMIT)
                .expect("the firmware boots"),
            "{clock:?}: firmware did not reach the main loop"
        );
        let wdcon = machine.board_mut().sfr_read(WDCON, SfrRead::Value);
        assert_eq!(
            wdcon & WDCON_EWT,
            WDCON_EWT,
            "{clock:?}: the image arms the watchdog"
        );

        // A watchdog time-out, applied as the machine applies one.
        machine.reset(Reset::Watchdog);
        assert_eq!(machine.take_reset(), Some(Reset::Watchdog));
        let mut resets = Vec::new();
        let start = machine.cpu().instructions();
        while machine.cpu().pc() != LOOP_BACK_EDGE {
            assert!(
                machine.cpu().instructions() - start < BOOT_LIMIT,
                "{clock:?}: no recovery after {resets:?}"
            );
            machine.step().expect("the firmware recovers");
            resets.extend(machine.take_reset());
        }
        assert_eq!(resets, [Reset::Reboot], "{clock:?}");
        let wdcon = machine.board_mut().sfr_read(WDCON, SfrRead::Value);
        assert_eq!(
            wdcon & (WDCON_EWT | WDCON_WTRF),
            WDCON_EWT,
            "{clock:?}: watchdog armed again and WTRF cleared"
        );
    }
}

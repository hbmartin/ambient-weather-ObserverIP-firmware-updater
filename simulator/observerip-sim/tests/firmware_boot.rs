//! Boots the stock 4.6.2 image on the synthetic boot shim, from reset to its main
//! loop, then boots again from the flash the first boot left behind.
//!
//! On blank configuration flash the image reports invalid configuration data and
//! stores its defaults through the shim's configuration store. The second boot must
//! accept them. Without a network it then fails DHCP and carries on initializing its
//! services.
//!
//! Requires `OBSERVERIP_FIRMWARE` naming the stock 4.6.2 image:
//!
//! ```text
//! OBSERVERIP_FIRMWARE=/path/to/WH26x2_v4.6.2_0xB064B0E2.bin \
//!     cargo test --release -p observerip-sim --test firmware_boot -- --ignored
//! ```

use std::env;
use std::path::PathBuf;

use observerip_sim::board::{Board, SystemClock};
use observerip_sim::boot::{BootRegion, CONFIG_SECTOR};
use observerip_sim::image::{ERASED, FirmwareImage};
use observerip_sim::machine::Machine;

/// CRC-32 in the stock 4.6.2 file name.
const FIRMWARE_CRC: u32 = 0xB064_B0E2;
/// Console line printed after the last service initializes.
const MAIN_LOOP_REACHED: &str = "DNS Initial OK!";
/// Instructions after which a boot that has not reached the main loop fails; the
/// image gets there in 80–100 million at 100 MHz, most of them DHCP's time-out.
const BOOT_LIMIT: u64 = 300_000_000;
/// Instructions between console checks.
const CHECK_INTERVAL: u64 = 1_000_000;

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

/// Runs from reset until the console shows [`MAIN_LOOP_REACHED`], returning the
/// console text and the flash contents.
fn boot(flash: Box<[u8]>) -> (String, Box<[u8]>) {
    let mut machine = Machine::new(Board::new(flash, SystemClock::Mhz100));
    let mut console = Vec::new();
    let mut executed = 0;
    while executed < BOOT_LIMIT {
        for _ in 0..CHECK_INTERVAL {
            if let Err(error) = machine.step() {
                console.extend(machine.board_mut().uart0_mut().take_output());
                panic!(
                    "stopped after {executed} instructions: {error}\n{}",
                    String::from_utf8_lossy(&console)
                );
            }
        }
        executed += CHECK_INTERVAL;
        console.extend(machine.board_mut().uart0_mut().take_output());
        let text = String::from_utf8_lossy(&console);
        if text.contains(MAIN_LOOP_REACHED) {
            let flash = machine.board().flash().to_vec().into_boxed_slice();
            return (text.into_owned(), flash);
        }
    }
    panic!(
        "no {MAIN_LOOP_REACHED:?} after {BOOT_LIMIT} instructions:\n{}",
        String::from_utf8_lossy(&console)
    );
}

#[test]
#[ignore = "requires OBSERVERIP_FIRMWARE"]
fn boots_to_the_main_loop_and_keeps_its_configuration() {
    let image = firmware();
    let (console, flash) = boot(image.flash_contents(&BootRegion::Synthetic.bytes()));
    for line in [
        "UART-0 init ok.",
        "WH2600 Firmware-Version 4.6.2",
        "Invalid configuration data!",
        "Failed to get IP address!",
        "HTTP init ok.",
    ] {
        assert!(
            console.contains(line),
            "first boot lacks {line:?}:\n{console}"
        );
    }
    assert!(
        !console.contains("Failed to program"),
        "the configuration store failed:\n{console}"
    );
    let start = usize::try_from(CONFIG_SECTOR.start).expect("small");
    assert!(
        flash[start..start + 4] != [ERASED; 4],
        "no configuration block in SA1"
    );

    let (console, _) = boot(flash);
    assert!(
        !console.contains("Invalid configuration data!"),
        "second boot rejects the stored block:\n{console}"
    );
}

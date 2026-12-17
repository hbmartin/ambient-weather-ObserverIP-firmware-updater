//! The stock 4.6.2 image that the ignored firmware tests run.

use std::env;
use std::path::PathBuf;

use observerip_sim::image::FirmwareImage;

/// CRC-32 in the stock 4.6.2 file name.
pub const FIRMWARE_CRC: u32 = 0xB064_B0E2;

/// The image that `OBSERVERIP_FIRMWARE` names, and its path. The tests depend on
/// the stock 4.6.2 image's addresses, so any other image fails here.
pub fn firmware() -> (PathBuf, FirmwareImage) {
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

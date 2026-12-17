//! Runtime firmware images as distributed by Ambient Weather.
//!
//! The 4.6.2 image starts with an `ASIX` container header and is linked to run at
//! program address [`LOAD_ADDRESS`]. The boot region below that address is not part of
//! the file (see `docs/ObserverIP-Simulator.md`).

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use crate::checksum::ones_complement_sum;

/// Program memory address of the first byte of the image (file offset 0).
///
/// Established by the reset jump at file `0x1F` (`02 00 9A 52`, FLAT `LJMP 0x009A52`)
/// and the interrupt handlers it reaches; see `docs/ObserverIP-HTTP-Server-v4.6.2.md`.
pub const LOAD_ADDRESS: u32 = 0x6000;

/// Program address of the image's FLAT-mode reset jump (file offset `0x1F`).
pub const ENTRY_ADDRESS: u32 = LOAD_ADDRESS + 0x1F;

/// Program address that hardware vector `v` is relocated to: `VECTOR_BASE + v`.
///
/// Each populated slot holds an `LJMP` to a handler whose register use matches the
/// interrupt of the same offset in AX11015 datasheet Table 18.
pub const VECTOR_BASE: u32 = LOAD_ADDRESS + 0x20;

/// Size of the on-chip flash in bytes (AX11015 datasheet §2.5).
pub const FLASH_SIZE: usize = 512 * 1024;

/// Value of erased flash: the datasheet §4.6.4 sector-erase poll waits for `0xFF`.
pub const ERASED: u8 = 0xFF;

const MAGIC: &[u8; 4] = b"ASIX";
const HEADER_LEN_OFFSET: usize = 0x08;
const IMAGE_LEN_OFFSET: usize = 0x0C;
const CHECKSUM_OFFSET: usize = 0x10;
const MIN_LEN: usize = 0x24;

/// A validated runtime image.
#[derive(Clone, PartialEq, Eq)]
pub struct FirmwareImage {
    bytes: Vec<u8>,
    header_len: u32,
}

impl fmt::Debug for FirmwareImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FirmwareImage")
            .field("len", &self.bytes.len())
            .field("header_len", &self.header_len)
            .field("crc32", &format_args!("{:08X}", self.crc32()))
            .finish()
    }
}

impl FirmwareImage {
    /// Reads and validates an image file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or fails [`FirmwareImage::parse`].
    pub fn load(path: &Path) -> Result<Self, LoadImageError> {
        let bytes = fs::read(path).map_err(LoadImageError::Io)?;
        Self::parse(bytes).map_err(LoadImageError::Invalid)
    }

    /// Validates the container header of `bytes`.
    ///
    /// The checks are the ones the 4.6.2 image itself establishes: the `ASIX` magic, a
    /// big-endian header length at `0x08`, and a big-endian total length at `0x0C` that
    /// equals the file size.
    ///
    /// # Errors
    ///
    /// Returns an error describing the first check that fails.
    pub fn parse(bytes: Vec<u8>) -> Result<Self, ParseImageError> {
        if bytes.len() < MIN_LEN {
            return Err(ParseImageError::TooShort { len: bytes.len() });
        }
        if &bytes[..4] != MAGIC {
            return Err(ParseImageError::BadMagic);
        }
        let header_len = read_be32(&bytes, HEADER_LEN_OFFSET);
        let declared_len = read_be32(&bytes, IMAGE_LEN_OFFSET);
        if usize::try_from(declared_len).ok() != Some(bytes.len()) {
            return Err(ParseImageError::LengthMismatch {
                declared: declared_len,
                actual: bytes.len(),
            });
        }
        if u32::try_from(bytes.len())
            .ok()
            .map(|len| LOAD_ADDRESS + len)
            > u32::try_from(FLASH_SIZE).ok()
        {
            return Err(ParseImageError::TooLarge { len: bytes.len() });
        }
        Ok(Self { bytes, header_len })
    }

    /// The image bytes, starting at [`LOAD_ADDRESS`].
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The header length field, which equals the vector-table offset in 4.6.2.
    #[must_use]
    pub fn header_len(&self) -> u32 {
        self.header_len
    }

    /// The 16-bit checksum at header offset `0x10`: the complement of the
    /// [`ones_complement_sum`] of the file with this word zeroed. In 4.6.2 it
    /// is `0xF592`. No instruction in the image addresses it directly, and what
    /// checks it, if anything, is not established.
    #[must_use]
    pub fn checksum(&self) -> u16 {
        u16::from_be_bytes([self.bytes[CHECKSUM_OFFSET], self.bytes[CHECKSUM_OFFSET + 1]])
    }

    /// Whether the file sums to `0xFFFF`, which a correct [`checksum`] makes
    /// it do.
    ///
    /// [`checksum`]: Self::checksum
    #[must_use]
    pub fn checksum_is_valid(&self) -> bool {
        ones_complement_sum(&self.bytes) == 0xFFFF
    }

    /// CRC-32 (IEEE) of the whole file, as used in Ambient Weather's file names.
    #[must_use]
    pub fn crc32(&self) -> u32 {
        crc32(&self.bytes)
    }

    /// Returns the bytes for program addresses `start..start + len`, if inside the image.
    #[must_use]
    pub fn slice_at(&self, start: u32, len: usize) -> Option<&[u8]> {
        let offset = usize::try_from(start.checked_sub(LOAD_ADDRESS)?).ok()?;
        self.bytes.get(offset..offset.checked_add(len)?)
    }

    /// Lays out on-chip flash: `boot` from address 0, erased bytes up to
    /// [`LOAD_ADDRESS`], then the image.
    ///
    /// # Panics
    ///
    /// Panics if `boot` is longer than [`LOAD_ADDRESS`]; [`FirmwareImage::parse`]
    /// already guarantees that the image fits.
    #[must_use]
    pub fn flash_contents(&self, boot: &[u8]) -> Box<[u8]> {
        let load = usize::try_from(LOAD_ADDRESS).expect("load address fits in usize");
        assert!(
            boot.len() <= load,
            "boot region of {} bytes overlaps the image at {LOAD_ADDRESS:#x}",
            boot.len()
        );
        let mut flash = vec![ERASED; FLASH_SIZE].into_boxed_slice();
        flash[..boot.len()].copy_from_slice(boot);
        flash[load..load + self.bytes.len()].copy_from_slice(&self.bytes);
        flash
    }
}

fn read_be32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// CRC-32 with the IEEE 802.3 polynomial, reflected, as computed by zlib.
#[must_use]
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Why an image file could not be loaded.
#[derive(Debug)]
#[non_exhaustive]
pub enum LoadImageError {
    /// Reading the file failed.
    Io(io::Error),
    /// The file is not a valid runtime image.
    Invalid(ParseImageError),
}

impl fmt::Display for LoadImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(_) => f.write_str("cannot read the firmware image"),
            Self::Invalid(_) => f.write_str("invalid firmware image"),
        }
    }
}

impl Error for LoadImageError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Invalid(error) => Some(error),
        }
    }
}

/// Why image bytes failed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParseImageError {
    /// Shorter than the header and reset jump.
    TooShort {
        /// File size in bytes.
        len: usize,
    },
    /// The file does not start with `ASIX`.
    BadMagic,
    /// The header's total length disagrees with the file size.
    LengthMismatch {
        /// Length in the header.
        declared: u32,
        /// File size in bytes.
        actual: usize,
    },
    /// The image would extend past the end of on-chip flash.
    TooLarge {
        /// File size in bytes.
        len: usize,
    },
}

impl fmt::Display for ParseImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort { len } => write!(f, "image is too short ({len} bytes)"),
            Self::BadMagic => f.write_str("image does not start with the ASIX signature"),
            Self::LengthMismatch { declared, actual } => write!(
                f,
                "header declares {declared} bytes but the file has {actual}"
            ),
            Self::TooLarge { len } => write!(
                f,
                "{len} bytes loaded at {LOAD_ADDRESS:#x} exceed the {FLASH_SIZE}-byte flash"
            ),
        }
    }
}

impl Error for ParseImageError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic(len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        bytes[..4].copy_from_slice(MAGIC);
        bytes[HEADER_LEN_OFFSET..HEADER_LEN_OFFSET + 4].copy_from_slice(&0x20_u32.to_be_bytes());
        let total = u32::try_from(len).expect("test images are small");
        bytes[IMAGE_LEN_OFFSET..IMAGE_LEN_OFFSET + 4].copy_from_slice(&total.to_be_bytes());
        bytes
    }

    #[test]
    fn the_header_checksum_covers_the_whole_file() {
        let mut bytes = synthetic(0x101);
        bytes[0x80] = 0x5A;
        let checksum = !ones_complement_sum(&bytes);
        bytes[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 2].copy_from_slice(&checksum.to_be_bytes());
        let image = FirmwareImage::parse(bytes.clone()).expect("valid header");
        assert_eq!(image.checksum(), checksum);
        assert!(image.checksum_is_valid());
        bytes[0x100] ^= 0x01;
        assert!(
            !FirmwareImage::parse(bytes)
                .expect("valid header")
                .checksum_is_valid()
        );
    }

    #[test]
    fn crc32_matches_the_zlib_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn accepts_a_consistent_header() {
        let image = FirmwareImage::parse(synthetic(0x100)).expect("valid header");
        assert_eq!(image.header_len(), 0x20);
        assert_eq!(image.slice_at(LOAD_ADDRESS, 4), Some(&b"ASIX"[..]));
        assert_eq!(image.slice_at(LOAD_ADDRESS + 0xFF, 2), None);
    }

    #[test]
    fn rejects_bad_magic_length_and_size() {
        let mut bad_magic = synthetic(0x100);
        bad_magic[0] = b'X';
        assert_eq!(
            FirmwareImage::parse(bad_magic),
            Err(ParseImageError::BadMagic)
        );

        let mut truncated = synthetic(0x100);
        truncated.pop();
        assert!(matches!(
            FirmwareImage::parse(truncated),
            Err(ParseImageError::LengthMismatch {
                declared: 0x100,
                ..
            })
        ));

        assert_eq!(
            FirmwareImage::parse(vec![0; 8]),
            Err(ParseImageError::TooShort { len: 8 })
        );
        assert!(matches!(
            FirmwareImage::parse(synthetic(FLASH_SIZE)),
            Err(ParseImageError::TooLarge { .. })
        ));
    }
}

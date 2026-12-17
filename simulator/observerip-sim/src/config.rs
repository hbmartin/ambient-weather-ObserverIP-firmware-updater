//! The 4.6.2 image's configuration block: its settings, as the image keeps
//! them at the start of flash sector SA1 ([`boot::CONFIG_SECTOR`]) and in xDATA
//! at [`RAM_COPY`].
//!
//! At boot the image reads [`BLOCK_LEN`] bytes from flash into [`RAM_COPY`]
//! (`0x04AF9A` calls `0x039E05`), and accepts them only when the block's
//! [`ones_complement_sum`] is `0xFFFF` (`0x02FACC`, called at `0x039FCF`) and
//! its length field holds [`BLOCK_LEN`] (`0x039FEC`). Otherwise it prints
//! `Invalid configuration data!` and stores its defaults. Saving (`0x04FDAF`)
//! writes the whole RAM copy back, with a fresh checksum.
//!
//! [`boot::CONFIG_SECTOR`]: crate::boot::CONFIG_SECTOR

use std::ops::Range;

use crate::checksum::ones_complement_sum;

/// The block's length in bytes, which it also stores at [`LENGTH`].
pub const BLOCK_LEN: usize = 0x14C;
/// xDATA address of the image's working copy.
pub const RAM_COPY: u16 = 0x2FBF;

/// The checksum: the complement of the ones' complement sum of the rest.
pub const CHECKSUM: Range<usize> = 0x00..0x02;
/// The block's length, big-endian.
pub const LENGTH: Range<usize> = 0x02..0x04;
/// The module's IPv4 address.
pub const IP_ADDRESS: Range<usize> = 0x04..0x08;
/// The module's subnet mask.
pub const SUBNET_MASK: Range<usize> = 0x08..0x0C;
/// The module's gateway.
pub const GATEWAY: Range<usize> = 0x0C..0x10;
/// The TFTP server an Upgrade request names.
pub const TFTP_SERVER: Range<usize> = 0x10..0x14;
/// The firmware file name an Upgrade request names: at most 63 bytes, then a
/// NUL.
pub const FILE_NAME: Range<usize> = 0x14..0x54;

/// Whether the image accepts `block`, the first [`BLOCK_LEN`] bytes of SA1.
#[must_use]
pub fn block_is_valid(block: &[u8]) -> bool {
    let Some(block) = block.get(..BLOCK_LEN) else {
        return false;
    };
    let length = u16::from_be_bytes([block[LENGTH.start], block[LENGTH.start + 1]]);
    ones_complement_sum(block) == 0xFFFF && usize::from(length) == BLOCK_LEN
}

/// The file name saved in `block`, without its terminator, or `None` if the
/// block is too short to hold the field or the field has no NUL.
#[must_use]
pub fn file_name(block: &[u8]) -> Option<&[u8]> {
    let field = block.get(FILE_NAME)?;
    let end = field.iter().position(|&byte| byte == 0)?;
    Some(&field[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block() -> Vec<u8> {
        let mut block = vec![0xFF; BLOCK_LEN];
        block[LENGTH].copy_from_slice(&u16::try_from(BLOCK_LEN).expect("small").to_be_bytes());
        block[FILE_NAME][..4].copy_from_slice(b"a.b\0");
        block[CHECKSUM].fill(0);
        let checksum = !ones_complement_sum(&block);
        block[CHECKSUM].copy_from_slice(&checksum.to_be_bytes());
        block
    }

    #[test]
    fn a_block_needs_its_checksum_and_its_length() {
        let good = block();
        assert!(block_is_valid(&good));
        assert!(!block_is_valid(&good[..BLOCK_LEN - 1]));
        let mut changed = good.clone();
        changed[0x40] ^= 1;
        assert!(!block_is_valid(&changed));
        // A length field that disagrees fails even with a matching checksum.
        let mut short = good.clone();
        short[LENGTH.start + 1] -= 1;
        short[CHECKSUM.start + 1] += 1;
        assert_eq!(ones_complement_sum(&short), 0xFFFF);
        assert!(!block_is_valid(&short));
    }

    #[test]
    fn a_file_name_ends_at_its_nul() {
        assert_eq!(file_name(&block()), Some(&b"a.b"[..]));
    }

    #[test]
    fn a_file_name_needs_its_field_and_a_nul() {
        let good = block();
        assert_eq!(file_name(&good[..FILE_NAME.end - 1]), None);
        let mut unterminated = good;
        unterminated[FILE_NAME].fill(b'a');
        assert_eq!(file_name(&unterminated), None);
    }
}

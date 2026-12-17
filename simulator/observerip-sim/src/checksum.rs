//! The 16-bit ones' complement sum (RFC 1071) that the image uses for its
//! configuration block and that guards the image file itself.

/// The ones' complement sum of `bytes` as big-endian 16-bit words, with a
/// trailing odd byte taken as the high byte of a last word. Data that carries
/// its own checksum, the complement of the sum of everything else, sums to
/// `0xFFFF`.
#[must_use]
pub fn ones_complement_sum(bytes: &[u8]) -> u16 {
    let mut words = bytes.chunks(2);
    let mut sum: u32 = 0;
    for word in &mut words {
        let high = u32::from(word[0]);
        let low = word.get(1).copied().map_or(0, u32::from);
        sum += high << 8 | low;
        // Fold as we go, so that no input can overflow the accumulator.
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    u16::try_from((sum & 0xFFFF) + (sum >> 16)).expect("folded to 16 bits")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_rfc_1071_example() {
        // RFC 1071 §3: the sum of 00 01 f2 03 f4 f5 f6 f7 is ddf2.
        assert_eq!(
            ones_complement_sum(&[0x00, 0x01, 0xF2, 0x03, 0xF4, 0xF5, 0xF6, 0xF7]),
            0xDDF2
        );
    }

    #[test]
    fn a_trailing_byte_is_the_high_half_of_a_word() {
        assert_eq!(ones_complement_sum(&[0x12]), 0x1200);
        assert_eq!(ones_complement_sum(&[0xFF, 0xFF, 0x00, 0x01]), 0x0001);
    }

    #[test]
    fn data_with_its_checksum_sums_to_all_ones() {
        let mut data = vec![0, 0, 0xAB, 0xCD, 0x12];
        let checksum = !ones_complement_sum(&data);
        data[..2].copy_from_slice(&checksum.to_be_bytes());
        assert_eq!(ones_complement_sum(&data), 0xFFFF);
    }
}

//! The NEC protocol's frame, as pulse timings.
//!
//! A frame is a long header, then four bytes each sent least significant
//! bit first (the address, its complement, the command, its complement),
//! then a closing mark. A bit is a mark and a space, and the space's
//! length says which bit. The carrier is 38 kHz, which is the only one a
//! Flirc sends.

/// The header's mark and space, in microseconds.
const HEADER: [u16; 2] = [9000, 4500];
/// A bit's mark, and the closing mark.
const MARK: u16 = 560;
/// The space after a zero bit's mark.
const ZERO_SPACE: u16 = 560;
/// The space after a one bit's mark.
const ONE_SPACE: u16 = 1690;

/// One frame for `address` and `command`: alternating mark and space
/// durations in microseconds, beginning and ending with a mark.
#[must_use]
pub(crate) fn frame(address: u8, command: u8) -> Vec<u16> {
    let mut timings = Vec::with_capacity(67);
    timings.extend(HEADER);
    for byte in [address, !address, command, !command] {
        for bit in 0..8 {
            timings.push(MARK);
            timings.push(if byte >> bit & 1 == 1 {
                ONE_SPACE
            } else {
                ZERO_SPACE
            });
        }
    }
    timings.push(MARK);
    timings
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frame that moved an LG C3's volume on the bench: address
    /// `0x04`, command `0x02`.
    #[test]
    fn a_frame_is_the_header_four_bytes_lsb_first_and_a_closing_mark() {
        let timings = frame(0x04, 0x02);
        assert_eq!(timings.len(), 2 + 4 * 8 * 2 + 1);
        assert_eq!(timings[..2], [9000, 4500]);
        assert_eq!(timings.last(), Some(&560));

        // Read the spaces back as bits, least significant first.
        let bytes: Vec<u8> = timings[2..66]
            .chunks(16)
            .map(|byte| {
                byte.chunks(2)
                    .enumerate()
                    .fold(0, |acc, (bit, pair)| acc | u8::from(pair[1] == 1690) << bit)
            })
            .collect();
        assert_eq!(bytes, [0x04, 0xFB, 0x02, 0xFD]);
    }
}

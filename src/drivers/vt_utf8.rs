//! Bounded, streaming UTF-8 decoder for kernel-VT output.
//!
//! The decoder owns no heap state and keeps at most one four-byte UTF-8
//! sequence.  A non-continuation byte after a pending prefix is reported as a
//! replacement plus a request to process that byte again; this preserves an
//! ASCII control/CSI byte instead of swallowing it.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The byte completed a Unicode scalar value.
    Scalar(u32),
    /// The input was malformed and consumed as U+FFFD.
    Replacement,
    /// More continuation bytes are required.
    Incomplete,
    /// Emit U+FFFD, then feed the same byte as the start of a new sequence.
    ReplacementAndReprocess,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Decoder {
    need: u8,
    codepoint: u32,
    minimum: u32,
}

impl Decoder {
    pub const fn new() -> Self {
        Self {
            need: 0,
            codepoint: 0,
            minimum: 0,
        }
    }

    pub const fn pending(&self) -> bool {
        self.need != 0
    }

    pub fn reset(&mut self) {
        self.need = 0;
        self.codepoint = 0;
        self.minimum = 0;
    }

    /// Feed one byte. The caller must re-feed the byte for
    /// [`Outcome::ReplacementAndReprocess`].
    pub fn feed(&mut self, byte: u8) -> Outcome {
        if self.need == 0 {
            if byte < 0x80 {
                return Outcome::Scalar(u32::from(byte));
            }
            let (need, codepoint, minimum) = match byte {
                0xC2..=0xDF => (1, u32::from(byte & 0x1F), 0x80),
                0xE0..=0xEF => (2, u32::from(byte & 0x0F), 0x800),
                0xF0..=0xF4 => (3, u32::from(byte & 0x07), 0x1_0000),
                _ => return Outcome::Replacement,
            };
            self.need = need;
            self.codepoint = codepoint;
            self.minimum = minimum;
            return Outcome::Incomplete;
        }

        if byte & 0xC0 != 0x80 {
            self.reset();
            return Outcome::ReplacementAndReprocess;
        }

        self.codepoint = (self.codepoint << 6) | u32::from(byte & 0x3F);
        self.need -= 1;
        if self.need != 0 {
            return Outcome::Incomplete;
        }

        let codepoint = self.codepoint;
        let valid = codepoint >= self.minimum
            && codepoint <= 0x10_FFFF
            && !(0xD800..=0xDFFF).contains(&codepoint);
        self.reset();
        if valid {
            Outcome::Scalar(codepoint)
        } else {
            Outcome::Replacement
        }
    }

    /// Finish an output stream or handoff. A pending prefix is truncated.
    pub fn finish(&mut self) -> Option<u32> {
        if self.pending() {
            self.reset();
            Some(0xFFFD)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Decoder, Outcome};

    fn decode(bytes: &[u8]) -> alloc::vec::Vec<u32> {
        let mut decoder = Decoder::new();
        let mut out = alloc::vec::Vec::new();
        for &byte in bytes {
            let mut byte = Some(byte);
            while let Some(current) = byte.take() {
                byte = match decoder.feed(current) {
                    Outcome::Scalar(value) => {
                        out.push(value);
                        None
                    }
                    Outcome::Replacement => {
                        out.push(0xFFFD);
                        None
                    }
                    Outcome::Incomplete => None,
                    Outcome::ReplacementAndReprocess => {
                        out.push(0xFFFD);
                        Some(current)
                    }
                };
            }
        }
        if let Some(value) = decoder.finish() {
            out.push(value);
        }
        out
    }

    #[test]
    fn accepts_scalars_and_split_sequences() {
        assert_eq!(
            decode("Aя界😀".as_bytes()),
            alloc::vec![0x41, 0x44F, 0x754C, 0x1F600]
        );
        assert_eq!(decode(&[0xF0, 0x9F]), alloc::vec![0xFFFD]);
    }

    #[test]
    fn invalid_sequences_replace_without_swallowing_ascii() {
        assert_eq!(
            decode(&[0xE2, b'(', b'X']),
            ['\u{FFFD}', '(', 'X'].map(u32::from)
        );
        assert_eq!(
            decode(&[0xC0, b'X', 0x80]),
            ['\u{FFFD}', 'X', '\u{FFFD}'].map(u32::from)
        );
        assert_eq!(decode(&[0xED, 0xA0, 0x80]), alloc::vec![0xFFFD]);
    }
}

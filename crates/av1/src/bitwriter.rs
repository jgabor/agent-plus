//! Bit-level writer for uncompressed AV1 headers and OBUs.

/// Writes big-endian bits to an in-memory byte buffer.
#[derive(Debug, Default)]
pub(crate) struct BitWriter {
    bytes: Vec<u8>,
    current: u8,
    bits_in_current: u8,
}

impl BitWriter {
    pub(crate) fn with_capacity(bytes: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(bytes),
            current: 0,
            bits_in_current: 0,
        }
    }

    /// Write a single bit.
    #[inline]
    pub(crate) fn write_bit(&mut self, bit: bool) {
        self.current = (self.current << 1) | u8::from(bit);
        self.bits_in_current += 1;
        if self.bits_in_current == 8 {
            self.bytes.push(self.current);
            self.current = 0;
            self.bits_in_current = 0;
        }
    }

    /// Write the low `count` bits of `value`, most significant bit first.
    pub(crate) fn write_bits(&mut self, value: u32, count: u8) {
        debug_assert!(count <= 32);
        for shift in (0..count).rev() {
            self.write_bit(((value >> shift) & 1) != 0);
        }
    }

    /// Pad with zero bits to the next byte boundary (`byte_alignment()`, §5.3.5).
    pub(crate) fn byte_align(&mut self) {
        if self.bits_in_current > 0 {
            self.current <<= 8 - self.bits_in_current;
            self.bytes.push(self.current);
            self.current = 0;
            self.bits_in_current = 0;
        }
    }

    /// Write AV1 `trailing_bits()` (§5.3.4): a single `1` bit followed by zero
    /// bits to the next byte boundary.
    pub(crate) fn write_trailing_bits(&mut self) {
        self.write_bit(true);
        self.byte_align();
    }

    /// Append raw bytes; writer must already be byte-aligned.
    pub(crate) fn write_bytes(&mut self, data: &[u8]) {
        debug_assert_eq!(self.bits_in_current, 0);
        self.bytes.extend_from_slice(data);
    }

    /// Finish writing and return the bytes; writer must be byte-aligned.
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        debug_assert_eq!(self.bits_in_current, 0);
        self.bytes
    }
}

/// Write an unsigned LEB128 integer (`leb128()`, AV1 §4.10.5).
pub(crate) fn write_leb128(out: &mut Vec<u8>, mut value: usize) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_bits_and_trailing_bits() {
        let mut w = BitWriter::with_capacity(4);
        w.write_bits(0b101, 3);
        w.write_trailing_bits();
        assert_eq!(w.into_bytes(), vec![0b1011_0000]);

        let mut w = BitWriter::with_capacity(4);
        w.write_bits(0xAB, 8);
        w.write_trailing_bits();
        assert_eq!(w.into_bytes(), vec![0xAB, 0x80]);
    }

    #[test]
    fn leb128_encoding() {
        let mut out = Vec::new();
        write_leb128(&mut out, 0);
        assert_eq!(out, vec![0x00]);
        out.clear();
        write_leb128(&mut out, 127);
        assert_eq!(out, vec![0x7F]);
        out.clear();
        write_leb128(&mut out, 128);
        assert_eq!(out, vec![0x80, 0x01]);
        out.clear();
        write_leb128(&mut out, 16384);
        assert_eq!(out, vec![0x80, 0x80, 0x01]);
    }
}

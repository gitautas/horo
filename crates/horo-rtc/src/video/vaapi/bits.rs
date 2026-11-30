//! Bit-level reading and writing of H.264 syntax: Exp-Golomb codes and
//! emulation prevention (the `00 00 03` escapes inside a NAL unit).

/// A NAL unit's payload with emulation prevention bytes removed.
pub fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &byte in nal {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

/// Insert emulation prevention bytes so no start code appears in `rbsp`.
pub fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + rbsp.len() / 64);
    let mut zeros = 0;
    for &byte in rbsp {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfData;

pub type Bits<T> = Result<T, OutOfData>;

/// Reads an unescaped RBSP bit by bit, most significant first.
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }

    /// Bits read so far.
    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn bit(&mut self) -> Bits<u32> {
        let byte = *self.data.get(self.pos / 8).ok_or(OutOfData)?;
        let bit = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Ok(u32::from(bit))
    }

    pub fn flag(&mut self) -> Bits<bool> {
        Ok(self.bit()? == 1)
    }

    pub fn bits(&mut self, n: u32) -> Bits<u32> {
        let mut value = 0;
        for _ in 0..n {
            value = value << 1 | self.bit()?;
        }
        Ok(value)
    }

    /// `ue(v)`.
    pub fn ue(&mut self) -> Bits<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err(OutOfData);
            }
        }
        Ok(((1u64 << zeros) - 1 + u64::from(self.bits(zeros)?)) as u32)
    }

    /// `se(v)`.
    pub fn se(&mut self) -> Bits<i32> {
        let code = self.ue()?;
        Ok(if code % 2 == 1 { code.div_ceil(2) as i32 } else { -((code / 2) as i32) })
    }

    /// Whether syntax remains before the RBSP's trailing bits.
    pub fn more_rbsp_data(&self) -> bool {
        let total = self.data.len() * 8;
        if self.pos >= total {
            return false;
        }
        // The stop bit is the last 1 in the data.
        let Some(last) = self.data.iter().rposition(|&b| b != 0) else { return false };
        let stop = last * 8 + 7 - self.data[last].trailing_zeros() as usize;
        self.pos < stop
    }
}

/// Writes bits most significant first.
#[derive(Default)]
pub struct BitWriter {
    data: Vec<u8>,
    bits: usize,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bit(&mut self, bit: bool) {
        if self.bits.is_multiple_of(8) {
            self.data.push(0);
        }
        if bit {
            *self.data.last_mut().unwrap() |= 0x80 >> (self.bits % 8);
        }
        self.bits += 1;
    }

    pub fn bits(&mut self, n: u32, value: u32) {
        for i in (0..n).rev() {
            self.bit(value >> i & 1 == 1);
        }
    }

    pub fn ue(&mut self, value: u32) {
        let code = u64::from(value) + 1;
        let len = 64 - code.leading_zeros();
        self.bits(len - 1, 0);
        for i in (0..len).rev() {
            self.bit(code >> i & 1 == 1);
        }
    }

    pub fn se(&mut self, value: i32) {
        self.ue(if value > 0 { (value as u32) * 2 - 1 } else { value.unsigned_abs() * 2 });
    }

    /// `rbsp_trailing_bits()`, then the bytes.
    pub fn finish(mut self) -> Vec<u8> {
        self.bit(true);
        while !self.bits.is_multiple_of(8) {
            self.bit(false);
        }
        self.data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb_roundtrips() {
        let mut w = BitWriter::new();
        for v in [0, 1, 2, 3, 7, 8, 255, 65_535] {
            w.ue(v);
        }
        for v in [0, 1, -1, 2, -2, 100, -100] {
            w.se(v);
        }
        w.bits(5, 0b10110);
        let data = w.finish();
        let mut r = BitReader::new(&data);
        for v in [0, 1, 2, 3, 7, 8, 255, 65_535] {
            assert_eq!(r.ue().unwrap(), v);
        }
        for v in [0, 1, -1, 2, -2, 100, -100] {
            assert_eq!(r.se().unwrap(), v);
        }
        assert_eq!(r.bits(5).unwrap(), 0b10110);
        assert!(!r.more_rbsp_data());
    }

    #[test]
    fn escaping_roundtrips() {
        let rbsp = [0x65, 0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 0, 0, 4, 0xff];
        let escaped = escape(&rbsp);
        assert_eq!(escaped, [0x65, 0, 0, 3, 0, 0, 3, 1, 0, 0, 3, 2, 0, 0, 3, 3, 0, 0, 4, 0xff]);
        assert_eq!(unescape(&escaped), rbsp);
    }
}

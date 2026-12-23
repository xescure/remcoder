use super::WalkError;

#[derive(Clone, Copy, Debug)]
pub struct Site {
    pub group: u32,
    pub part: u16,
    pub ent: i32,
    pub slot: u64,
    pub is_field_value: bool,
    pub stored_per_series: bool,
    pub width: u8,
    pub num: Num,
    pub cross_field_prediction: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Num {
    #[default]
    ModularUint,
    ZigzagSigned,
    F32Bits,
}

pub const NOT_A_NUMBER_WIDTH: u8 = 0;
pub const VARINT_WIDTH: u8 = 65;
pub const CATEGORY_WIDTH: u8 = 66;

impl Site {
    pub const fn new(group: u32, part: u16) -> Self {
        Self {
            group,
            part,
            ent: -1,
            slot: 0,
            is_field_value: false,
            stored_per_series: false,
            width: NOT_A_NUMBER_WIDTH,
            num: Num::ModularUint,
            cross_field_prediction: None,
        }
    }

    pub const fn with_part(self, part: u16) -> Self {
        Self { part, ..self }
    }

    pub const fn selector(self) -> Self {
        Self {
            part: self.part | SELECTOR,
            width: NOT_A_NUMBER_WIDTH,
            ..self
        }
    }

    pub const fn sized(self, width: u8) -> Self {
        Self { width, ..self }
    }
}

pub const SELECTOR: u16 = 0x8000;

pub trait Sink {
    fn put(&mut self, site: Site, value: u64) -> Result<(), WalkError>;
}

pub trait Source {
    fn take(&mut self, site: Site) -> Result<u64, WalkError>;
}

pub trait BitIo {
    fn bits(&mut self, site: Site, n: u32) -> Result<u64, WalkError>;
    fn ubitvar(&mut self, site: Site) -> Result<u32, WalkError>;
    fn ubitvarfp(&mut self, site: Site) -> Result<u32, WalkError>;
    fn uvarint(&mut self, site: Site, max_bytes: u32) -> Result<u64, WalkError>;
    fn field_op(&mut self, site: Site) -> Result<usize, WalkError>;
    fn trailer(&mut self, site: Site) -> Result<(), WalkError>;
    fn position(&self) -> usize;
}

const UBITVAR_EXTRA_BITS_BY_SELECTOR: [u32; 4] = [0, 4, 8, 28];
const UBITVARFP_PAYLOAD_BITS_BY_SELECTOR: [u32; 5] = [2, 4, 10, 17, 31];

pub fn mask(n: u32) -> u64 {
    match n {
        64.. => u64::MAX,
        n => (1 << n) - 1,
    }
}

pub struct Split<'a, S> {
    data: &'a [u8],
    pos: usize,
    pub sink: S,
}

impl<'a, S: Sink> Split<'a, S> {
    pub fn new(data: &'a [u8], sink: S) -> Self {
        Self { data, pos: 0, sink }
    }

    fn bits_left(&self) -> usize {
        self.data.len() * 8 - self.pos
    }

    fn peek(&self, n: u32) -> u64 {
        let byte = self.pos / 8;
        let shift = self.pos % 8;
        let value = match self.data.get(byte..byte + 8) {
            Some(&[b0, b1, b2, b3, b4, b5, b6, b7]) if n <= 56 => {
                u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7]) >> shift
            }
            _ => {
                let mut padded = [0u8; 16];
                let rest = self.data.get(byte..).unwrap_or_default();
                let take = rest.len().min(16);
                padded[..take].copy_from_slice(&rest[..take]);
                (u128::from_le_bytes(padded) >> shift) as u64
            }
        };
        value & mask(n)
    }

    fn read(&mut self, n: u32) -> Result<u64, WalkError> {
        if n > 64 || n as usize > self.bits_left() {
            return Err(WalkError::Truncated);
        }
        let value = self.peek(n);
        self.pos += n as usize;
        Ok(value)
    }
}

impl<S: Sink> BitIo for Split<'_, S> {
    fn bits(&mut self, site: Site, n: u32) -> Result<u64, WalkError> {
        let value = self.read(n)?;
        self.sink.put(site.sized(n as u8), value)?;
        Ok(value)
    }

    fn ubitvar(&mut self, site: Site) -> Result<u32, WalkError> {
        let head = self.read(6)? as u32;
        let selector = (head >> 4) & 3;
        let extra = self.read(UBITVAR_EXTRA_BITS_BY_SELECTOR[selector as usize])? as u32;
        let value = match selector {
            0 => head,
            _ => (head & 15) | extra << 4,
        };
        self.sink.put(site.selector(), u64::from(selector))?;
        self.sink.put(site.sized(32), u64::from(value))?;
        Ok(value)
    }

    fn ubitvarfp(&mut self, site: Site) -> Result<u32, WalkError> {
        let mut selector = 0;
        while selector < 4 && self.read(1)? == 0 {
            selector += 1;
        }
        let value = self.read(UBITVARFP_PAYLOAD_BITS_BY_SELECTOR[selector])? as u32;
        self.sink.put(site.selector(), selector as u64)?;
        self.sink.put(site.sized(31), u64::from(value))?;
        Ok(value)
    }

    fn uvarint(&mut self, site: Site, max_bytes: u32) -> Result<u64, WalkError> {
        let mut value = 0u64;
        for i in 0..max_bytes {
            let byte = self.read(8)?;
            let tenth_byte_overflows_u64 = i == 9 && byte & 0x7e != 0;
            if tenth_byte_overflows_u64 {
                return Err(WalkError::NonCanonicalVarint);
            }
            value |= (byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                if varint_len(value) != i + 1 {
                    return Err(WalkError::NonCanonicalVarint);
                }
                self.sink.put(site.sized(VARINT_WIDTH), value)?;
                return Ok(value);
            }
        }
        Err(WalkError::NonCanonicalVarint)
    }

    fn field_op(&mut self, site: Site) -> Result<usize, WalkError> {
        let available = self
            .bits_left()
            .min(super::path::LONGEST_OP_CODE_BITS as usize) as u32;
        let (op, len) = super::path::decode_op(self.peek(available), available)?;
        self.pos += len as usize;
        self.sink.put(site.sized(CATEGORY_WIDTH), op as u64)?;
        Ok(op)
    }

    fn position(&self) -> usize {
        self.pos
    }

    fn trailer(&mut self, site: Site) -> Result<(), WalkError> {
        let rest = self.data.len() * 8 - self.pos;
        self.sink.put(site.sized(NOT_A_NUMBER_WIDTH), rest as u64)?;
        let tail = site.with_part(site.part + 1);
        while self.pos < self.data.len() * 8 {
            let n = (self.data.len() * 8 - self.pos).min(8) as u32;
            let value = self.read(n)?;
            self.sink.put(tail.sized(NOT_A_NUMBER_WIDTH), value)?;
        }
        Ok(())
    }
}

pub fn varint_len(value: u64) -> u32 {
    (64 - value.leading_zeros()).div_ceil(7).max(1)
}

#[derive(Default)]
pub struct BitWriter {
    bytes: Vec<u8>,
    pending: u64,
    pending_bits: u32,
}

impl BitWriter {
    pub fn push(&mut self, value: u64, n: u32) {
        if n == 0 {
            return;
        }
        let value = value & mask(n);
        let free = 64 - self.pending_bits;
        self.pending |= value << self.pending_bits;
        if n < free {
            self.pending_bits += n;
            return;
        }
        self.bytes.extend_from_slice(&self.pending.to_le_bytes());
        self.pending = value.checked_shr(free).unwrap_or(0);
        self.pending_bits = n - free;
    }

    pub fn bit_len(&self) -> usize {
        self.bytes.len() * 8 + self.pending_bits as usize
    }

    pub fn into_bytes(mut self) -> Result<Vec<u8>, WalkError> {
        match self.pending_bits % 8 {
            0 => {
                let whole = (self.pending_bits / 8) as usize;
                self.bytes
                    .extend_from_slice(&self.pending.to_le_bytes()[..whole]);
                Ok(self.bytes)
            }
            _ => Err(WalkError::PartialByte),
        }
    }
}

pub struct Join<S> {
    pub out: BitWriter,
    pub source: S,
}

impl<S: Source> Join<S> {
    pub fn new(source: S) -> Self {
        Self {
            out: BitWriter::default(),
            source,
        }
    }

    fn checked(value: u64, n: u32) -> Result<u64, WalkError> {
        match value & !mask(n) {
            0 => Ok(value),
            _ => Err(WalkError::TokenOutOfRange),
        }
    }
}

impl<S: Source> BitIo for Join<S> {
    fn bits(&mut self, site: Site, n: u32) -> Result<u64, WalkError> {
        let value = Self::checked(self.source.take(site.sized(n as u8))?, n)?;
        self.out.push(value, n);
        Ok(value)
    }

    fn ubitvar(&mut self, site: Site) -> Result<u32, WalkError> {
        let selector = Self::checked(self.source.take(site.selector())?, 2)? as u32;
        let extra = UBITVAR_EXTRA_BITS_BY_SELECTOR[selector as usize];
        let value = self.source.take(site.sized(32))?;
        let high = Self::checked(value >> 4, extra)?;
        self.out.push(value & 15 | u64::from(selector) << 4, 6);
        self.out.push(high, extra);
        Ok(value as u32)
    }

    fn ubitvarfp(&mut self, site: Site) -> Result<u32, WalkError> {
        let selector = self.source.take(site.selector())? as usize;
        let payload = *UBITVARFP_PAYLOAD_BITS_BY_SELECTOR
            .get(selector)
            .ok_or(WalkError::TokenOutOfRange)?;
        let value = Self::checked(self.source.take(site.sized(31))?, payload)?;
        match selector {
            4 => self.out.push(0, 4),
            s => self.out.push(1 << s, s as u32 + 1),
        }
        self.out.push(value, payload);
        Ok(value as u32)
    }

    fn uvarint(&mut self, site: Site, max_bytes: u32) -> Result<u64, WalkError> {
        let value = self.source.take(site.sized(VARINT_WIDTH))?;
        let len = varint_len(value);
        if len > max_bytes {
            return Err(WalkError::TokenOutOfRange);
        }
        (0..len).for_each(|i| {
            let more = if i + 1 < len { 0x80 } else { 0 };
            self.out.push((value >> (7 * i)) & 0x7f | more, 8);
        });
        Ok(value)
    }

    fn field_op(&mut self, site: Site) -> Result<usize, WalkError> {
        let op = self.source.take(site.sized(CATEGORY_WIDTH))? as usize;
        let (code, len) = super::path::op_code(op).ok_or(WalkError::TokenOutOfRange)?;
        self.out.push(code, len);
        Ok(op)
    }

    fn position(&self) -> usize {
        self.out.bit_len()
    }

    fn trailer(&mut self, site: Site) -> Result<(), WalkError> {
        let mut rest = self.source.take(site.sized(NOT_A_NUMBER_WIDTH))?;
        let tail = site.with_part(site.part + 1);
        while rest > 0 {
            let n = rest.min(8) as u32;
            let value = Self::checked(self.source.take(tail.sized(NOT_A_NUMBER_WIDTH))?, n)?;
            self.out.push(value, n);
            rest -= u64::from(n);
        }
        Ok(())
    }
}

pub struct Discard;

impl Sink for Discard {
    fn put(&mut self, _: Site, _: u64) -> Result<(), WalkError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct Tape(VecDeque<u64>);

    impl Sink for &mut Tape {
        fn put(&mut self, _: Site, value: u64) -> Result<(), WalkError> {
            self.0.push_back(value);
            Ok(())
        }
    }

    impl Source for &mut Tape {
        fn take(&mut self, _: Site) -> Result<u64, WalkError> {
            self.0.pop_front().ok_or(WalkError::Truncated)
        }
    }

    const S: Site = Site::new(0, 0);

    fn assert_split_then_join_gives_back(
        data: &[u8],
        script: impl Fn(&mut dyn BitIo) -> Result<(), WalkError>,
    ) {
        let mut tape = Tape::default();
        let mut split = Split::new(data, &mut tape);
        script(&mut split).expect("split");
        split.trailer(S).expect("trailer");
        let mut join = Join::new(&mut tape);
        script(&mut join).expect("join");
        join.trailer(S).expect("join trailer");
        let rebuilt = join.out.into_bytes().expect("whole bytes");
        assert!(tape.0.is_empty());
        assert_eq!(rebuilt, data);
    }

    fn xorshift_bytes(seed: u64, n: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn fixed_widths_at_every_alignment() {
        for seed in 0..64 {
            let data = xorshift_bytes(seed, 40);
            assert_split_then_join_gives_back(&data, |io| {
                for n in [1, 3, 7, 8, 13, 17, 32, 33, 64] {
                    io.bits(S, n)?;
                }
                Ok(())
            });
        }
    }

    #[test]
    fn ubitvar_and_field_path_ubitvar_forms_round_trip() {
        for seed in 0..256 {
            let data = xorshift_bytes(seed, 24);
            assert_split_then_join_gives_back(&data, |io| {
                io.ubitvar(S)?;
                io.ubitvarfp(S)?;
                io.ubitvar(S)?;
                io.ubitvarfp(S)?;
                Ok(())
            });
        }
    }

    #[test]
    fn canonical_varints_of_every_length_round_trip_off_byte_alignment() {
        let mut w = BitWriter::default();
        w.push(1, 3);
        for v in [0u64, 1, 127, 128, 300, u64::from(u32::MAX), u64::MAX] {
            (0..varint_len(v)).for_each(|i| {
                let more = if i + 1 < varint_len(v) { 0x80 } else { 0 };
                w.push((v >> (7 * i)) & 0x7f | more, 8);
            });
        }
        w.push(0, 5);
        let data = w.into_bytes().expect("whole bytes");
        assert_split_then_join_gives_back(&data, |io| {
            io.bits(S, 3)?;
            for max in [5, 5, 5, 5, 5, 5, 10] {
                io.uvarint(S, max)?;
            }
            Ok(())
        });
    }

    #[test]
    fn varint_with_a_redundant_zero_byte_is_refused() {
        let data = [0x80, 0x00];
        let mut tape = Tape::default();
        let mut split = Split::new(&data, &mut tape);
        assert_eq!(split.uvarint(S, 5), Err(WalkError::NonCanonicalVarint));
    }

    #[test]
    fn huffman_coded_field_ops_round_trip() {
        for seed in 0..256 {
            let data = xorshift_bytes(seed, 16);
            assert_split_then_join_gives_back(&data, |io| {
                for _ in 0..6 {
                    io.field_op(S)?;
                }
                Ok(())
            });
        }
    }
}

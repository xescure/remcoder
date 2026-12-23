#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PacketError {
    LongType,
    LongSize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub kind: u32,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub messages: Vec<Message>,
    pub tail_bits: usize,
    pub tail: Vec<u8>,
}

pub(super) struct Reader<'a> {
    pub(super) b: &'a [u8],
    pub(super) pos: usize,
}

impl Reader<'_> {
    pub(super) fn left(&self) -> usize {
        self.b.len() * 8 - self.pos
    }

    pub(super) fn bits(&mut self, n: usize) -> Option<u32> {
        if n > self.left() {
            return None;
        }
        let mut v = 0u64;
        let mut got = 0;
        while got < n {
            let byte = self.b[(self.pos + got) / 8];
            let off = (self.pos + got) % 8;
            let take = (8 - off).min(n - got);
            v |= u64::from((byte >> off) & ((1u16 << take) - 1) as u8) << got;
            got += take;
        }
        self.pos += n;
        Some(v as u32)
    }

    pub(super) fn bytes(&mut self, n: usize) -> Option<Vec<u8>> {
        if n.checked_mul(8)? > self.left() {
            return None;
        }
        let off = self.pos % 8;
        let start = self.pos / 8;
        let out = match off {
            0 => self.b[start..start + n].to_vec(),
            _ => shifted_down(&self.b[start..=start + n], off),
        };
        self.pos += n * 8;
        Some(out)
    }
}

fn shifted_down(src: &[u8], off: usize) -> Vec<u8> {
    let n = src.len() - 1;
    let mut out = Vec::with_capacity(n);
    let mut i = 0;
    while i + 8 <= n {
        let mut le = [0u8; 8];
        le.copy_from_slice(&src[i..i + 8]);
        let w = u64::from_le_bytes(le) >> off | u64::from(src[i + 8]) << (64 - off);
        out.extend_from_slice(&w.to_le_bytes());
        i += 8;
    }
    out.extend((i..n).map(|i| (src[i] >> off) | (src[i + 1] << (8 - off))));
    out
}

pub(super) const UBITVAR_EXTRA: [usize; 4] = [0, 4, 8, 28];

pub(super) fn ubitvar_selector(v: u32) -> usize {
    match v {
        0..16 => 0,
        16..256 => 1,
        256..4096 => 2,
        _ => 3,
    }
}

pub(super) fn read_ubitvar(r: &mut Reader<'_>) -> Option<Result<u32, PacketError>> {
    let head = r.bits(6)?;
    let sel = (head >> 4) as usize;
    let ext = r.bits(UBITVAR_EXTRA[sel])?;
    let v = (head & 15) | (ext << 4);
    Some(match ubitvar_selector(v) == sel {
        true => Ok(v),
        false => Err(PacketError::LongType),
    })
}

pub(super) fn read_varint8(r: &mut Reader<'_>) -> Option<Result<u32, PacketError>> {
    let mut v = 0u32;
    for (i, shift) in (0..35).step_by(7).enumerate() {
        let byte = r.bits(8)?;
        v |= (byte & 0x7f) << shift;
        if byte < 0x80 {
            let ok = (i == 0 || byte != 0) && (shift < 28 || byte < 16);
            return Some(if ok {
                Ok(v)
            } else {
                Err(PacketError::LongSize)
            });
        }
    }
    Some(Err(PacketError::LongSize))
}

fn read_message_unless_cut_off(r: &mut Reader<'_>) -> Option<Result<Message, PacketError>> {
    let kind = match read_ubitvar(r)? {
        Ok(k) => k,
        Err(e) => return Some(Err(e)),
    };
    let size = match read_varint8(r)? {
        Ok(s) => s,
        Err(e) => return Some(Err(e)),
    };
    let payload = r.bytes(size as usize)?;
    Some(Ok(Message { kind, payload }))
}

pub fn parse(data: &[u8]) -> Result<Packet, PacketError> {
    let mut r = Reader { b: data, pos: 0 };
    let mut messages = Vec::new();
    while r.left() >= 8 {
        let start = r.pos;
        match read_message_unless_cut_off(&mut r) {
            Some(Ok(m)) => messages.push(m),
            Some(Err(e)) => return Err(e),
            None => {
                r.pos = start;
                break;
            }
        }
    }
    let tail_bits = r.left();
    let mut tail = Vec::with_capacity(tail_bits.div_ceil(8));
    while r.left() > 0 {
        let n = r.left().min(8);
        tail.push(r.bits(n).map_or(0, |v| v as u8));
    }
    Ok(Packet {
        messages,
        tail_bits,
        tail,
    })
}

pub(super) struct Writer {
    pub(super) out: Vec<u8>,
    pub(super) bits: usize,
}

impl Writer {
    pub(super) fn put(&mut self, mut v: u64, mut n: usize) {
        while n > 0 {
            let off = self.bits % 8;
            if off == 0 {
                self.out.push(0);
            }
            let take = (8 - off).min(n);
            let last = self.out.len() - 1;
            self.out[last] |= ((v & ((1 << take) - 1)) as u8) << off;
            v >>= take;
            n -= take;
            self.bits += take;
        }
    }

    pub(super) fn new() -> Self {
        Self {
            out: Vec::new(),
            bits: 0,
        }
    }

    pub(super) fn put_ubitvar(&mut self, v: u32) {
        let sel = ubitvar_selector(v);
        self.put(u64::from(v & 15) | ((sel as u64) << 4), 6);
        self.put(u64::from(v >> 4), UBITVAR_EXTRA[sel]);
    }

    pub(super) fn put_varint8(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.put((v & 0x7f) | 0x80, 8);
            v >>= 7;
        }
        self.put(v, 8);
    }

    pub(super) fn put_bytes(&mut self, b: &[u8]) {
        match self.bits % 8 {
            0 => {
                self.out.extend_from_slice(b);
                self.bits += b.len() * 8;
            }
            off => {
                let mut carry = self.out.pop().unwrap_or(0);
                self.out.reserve(b.len() + 1);
                let (words, rest) = b.as_chunks::<8>();
                let mut wide_carry = u64::from(carry);
                for &word in words {
                    let w = u64::from_le_bytes(word);
                    self.out
                        .extend_from_slice(&(w << off | wide_carry).to_le_bytes());
                    wide_carry = w >> (64 - off);
                }
                carry = wide_carry as u8;
                for &x in rest {
                    self.out.push(carry | x << off);
                    carry = x >> (8 - off);
                }
                self.out.push(carry);
                self.bits += b.len() * 8;
            }
        }
    }
}

pub fn write(
    messages: impl IntoIterator<Item = (u32, Vec<u8>)>,
    tail_bits: usize,
    tail: &[u8],
) -> Vec<u8> {
    let mut w = Writer::new();
    for (kind, payload) in messages {
        w.put_ubitvar(kind);
        w.put_varint8(payload.len() as u64);
        w.put_bytes(&payload);
    }
    let mut left = tail_bits;
    for &b in tail {
        let n = left.min(8);
        w.put(u64::from(b), n);
        left -= n;
    }
    w.out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_round_trip() {
        let msgs = vec![
            (4u32, vec![8, 1, 16, 2]),
            (55, vec![0xaa; 300]),
            (300, vec![]),
            (5000, vec![1]),
        ];
        let data = write(msgs.clone(), 5, &[0b10110]);
        let p = parse(&data).unwrap();
        assert_eq!(
            p.messages
                .iter()
                .map(|m| (m.kind, m.payload.clone()))
                .collect::<Vec<_>>(),
            msgs
        );
        let tail_padded_to_a_whole_byte = (8, vec![0b10110]);
        assert_eq!((p.tail_bits, p.tail.clone()), tail_padded_to_a_whole_byte);
        assert_eq!(
            write(
                p.messages.into_iter().map(|m| (m.kind, m.payload)),
                p.tail_bits,
                &p.tail
            ),
            data
        );
    }

    #[test]
    fn bytes_put_at_any_bit_offset_land_as_if_put_one_by_one() {
        let bytes: Vec<u8> = (0..40u8).map(|i| i.wrapping_mul(37) ^ 0xa5).collect();
        for lead in 0..8 {
            let mut whole = Writer::new();
            let mut one_by_one = Writer::new();
            whole.put(0b101_1011, lead);
            one_by_one.put(0b101_1011, lead);
            whole.put_bytes(&bytes);
            bytes.iter().for_each(|&b| one_by_one.put(u64::from(b), 8));
            whole.put(1, 3);
            one_by_one.put(1, 3);
            assert_eq!(whole.out, one_by_one.out, "lead {lead}");
            assert_eq!(whole.bits, one_by_one.bits);
        }
    }

    #[test]
    fn bytes_read_at_any_bit_offset_are_those_written_there() {
        let bytes: Vec<u8> = (0..41u8).map(|i| i.wrapping_mul(91) ^ 0x3c).collect();
        for lead in 0..8 {
            for n in [0, 1, 7, 8, 9, 16, 17, 41] {
                let mut w = Writer::new();
                w.put(0b110_1001, lead);
                w.put_bytes(&bytes[..n]);
                w.put(0b101, 3);
                let mut r = Reader {
                    b: &w.out,
                    pos: lead,
                };
                assert_eq!(r.bytes(n), Some(bytes[..n].to_vec()), "lead {lead} n {n}");
                assert_eq!(r.bits(3), Some(0b101));
            }
        }
    }

    #[test]
    fn cut_message_goes_to_tail() {
        let mut data = write(vec![(4u32, vec![1, 2, 3]), (7, vec![9; 20])], 0, &[]);
        data.truncate(data.len() - 10);
        let p = parse(&data).unwrap();
        assert_eq!(p.messages.len(), 1);
        assert_eq!(
            write(
                p.messages.into_iter().map(|m| (m.kind, m.payload)),
                p.tail_bits,
                &p.tail
            ),
            data
        );
    }

    #[test]
    fn long_type_is_refused() {
        let type_3_with_selector_1 = [0x13, 0x00, 0x00];
        assert_eq!(parse(&type_3_with_selector_1), Err(PacketError::LongType));
    }
}

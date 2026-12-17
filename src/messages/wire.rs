#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WireError {
    Truncated,
    LongVarint,
    FieldZero,
    WireType(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value<'a> {
    Varint(u64),
    Fixed64(u64),
    Len(&'a [u8]),
    Fixed32(u32),
    BareTag,
}

impl Value<'_> {
    pub fn wire_type(&self) -> u8 {
        match self {
            Value::Varint(_) => 0,
            Value::Fixed64(_) => 1,
            Value::Len(_) => 2,
            Value::Fixed32(_) => 5,
            Value::BareTag => 7,
        }
    }
}

pub fn varint_len(mut v: u64) -> usize {
    let mut n = 1;
    while v >= 0x80 {
        v >>= 7;
        n += 1;
    }
    n
}

pub fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub fn read_varint(b: &[u8], pos: &mut usize) -> Result<u64, WireError> {
    let start = *pos;
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *b.get(*pos).ok_or(WireError::Truncated)?;
        *pos += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            let single_byte = *pos - start == 1;
            let ends_in_zero_group = !single_byte && byte == 0;
            let overflows_u64 = shift == 63 && byte > 1;
            return if !ends_in_zero_group && !overflows_u64 {
                Ok(value)
            } else {
                Err(WireError::LongVarint)
            };
        }
    }
    Err(WireError::LongVarint)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field<'a> {
    pub number: u32,
    pub value: Value<'a>,
}

pub fn read_field<'a>(b: &'a [u8], pos: &mut usize) -> Result<Field<'a>, WireError> {
    let tag = read_varint(b, pos)?;
    let number = u32::try_from(tag >> 3).map_err(|_| WireError::LongVarint)?;
    if number == 0 {
        return Err(WireError::FieldZero);
    }
    let take = |pos: &mut usize, n: usize| -> Result<&'a [u8], WireError> {
        let end = pos.checked_add(n).ok_or(WireError::Truncated)?;
        let s = b.get(*pos..end).ok_or(WireError::Truncated)?;
        *pos = end;
        Ok(s)
    };
    let value = match (tag & 7) as u8 {
        0 => Value::Varint(read_varint(b, pos)?),
        1 => Value::Fixed64(u64::from_le_bytes(fixed(take(pos, 8)?))),
        2 => {
            let n = usize::try_from(read_varint(b, pos)?).map_err(|_| WireError::Truncated)?;
            Value::Len(take(pos, n)?)
        }
        5 => Value::Fixed32(u32::from_le_bytes(fixed(take(pos, 4)?))),
        7 => Value::BareTag,
        w => return Err(WireError::WireType(w)),
    };
    Ok(Field { number, value })
}

fn fixed<const N: usize>(s: &[u8]) -> [u8; N] {
    let mut a = [0u8; N];
    a.copy_from_slice(s);
    a
}

pub fn read_message(b: &[u8]) -> Result<Vec<Field<'_>>, WireError> {
    let mut pos = 0;
    let mut out = Vec::new();
    while pos < b.len() {
        out.push(read_field(b, &mut pos)?);
    }
    Ok(out)
}

pub fn put_tag(out: &mut Vec<u8>, number: u32, wire_type: u8) {
    put_varint(out, (u64::from(number) << 3) | u64::from(wire_type));
}

pub fn put_field(out: &mut Vec<u8>, f: &Field<'_>) {
    put_tag(out, f.number, f.value.wire_type());
    match f.value {
        Value::Varint(v) => put_varint(out, v),
        Value::Fixed64(v) => out.extend_from_slice(&v.to_le_bytes()),
        Value::Len(s) => {
            put_varint(out, s.len() as u64);
            out.extend_from_slice(s);
        }
        Value::Fixed32(v) => out.extend_from_slice(&v.to_le_bytes()),
        Value::BareTag => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortest_varints_only() {
        let mut p = 0;
        assert_eq!(read_varint(&[0x80, 0x01], &mut p), Ok(128));
        p = 0;
        assert_eq!(
            read_varint(&[0x80, 0x00], &mut p),
            Err(WireError::LongVarint)
        );
        p = 0;
        assert_eq!(read_varint(&[0x00], &mut p), Ok(0));
        let mut max = Vec::new();
        put_varint(&mut max, u64::MAX);
        p = 0;
        assert_eq!(read_varint(&max, &mut p), Ok(u64::MAX));
        max[9] = 2;
        p = 0;
        assert_eq!(read_varint(&max, &mut p), Err(WireError::LongVarint));
    }

    #[test]
    fn message_rebuilds() {
        let msg = [
            0x08, 0x96, 0x01, 0x12, 0x02, b'h', b'i', 0x1d, 1, 2, 3, 4, 0x21, 1, 2, 3, 4, 5, 6, 7,
            8, 0x0f,
        ];
        let fields = read_message(&msg).unwrap();
        let mut out = Vec::new();
        fields.iter().for_each(|f| put_field(&mut out, f));
        assert_eq!(out, msg);
        assert_eq!(read_message(&[0x08]), Err(WireError::Truncated));
        assert_eq!(read_message(&[0x0b]), Err(WireError::WireType(3)));
        assert_eq!(read_message(&[0x00, 0x00]), Err(WireError::FieldZero));
    }
}

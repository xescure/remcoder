use crate::pb;

const LONGEST_LEN: usize = 10;
const LONGEST_LAST_BYTE_MAX: u8 = 1;

pub fn write(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

pub fn len(v: u64) -> usize {
    (64 - (v | 1).leading_zeros() as usize).div_ceil(7)
}

#[inline]
pub fn read(b: &[u8], p: &mut usize) -> Option<u64> {
    let start = *p;
    if let Some(&byte) = b.get(start)
        && byte < 0x80
    {
        *p = start + 1;
        return Some(u64::from(byte));
    }
    let mut q = start;
    let v = pb::varint(b, &mut q)?;
    if !is_shortest_form(v, &b[start..q]) {
        return None;
    }
    *p = q;
    Some(v)
}

fn is_shortest_form(v: u64, encoded: &[u8]) -> bool {
    let n = encoded.len();
    n == len(v) && !(n == LONGEST_LEN && encoded[n - 1] > LONGEST_LAST_BYTE_MAX)
}

pub fn take(s: &mut &[u8]) -> Option<u64> {
    let mut p = 0;
    let v = read(s, &mut p)?;
    *s = &s[p..];
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortest_form_round_trips() {
        for v in [
            0,
            1,
            127,
            128,
            16383,
            16384,
            u64::from(u32::MAX),
            u64::MAX - 1,
            u64::MAX,
        ] {
            let mut b = Vec::new();
            write(&mut b, v);
            assert_eq!(b.len(), len(v));
            let mut p = 0;
            assert_eq!(read(&b, &mut p), Some(v));
            assert_eq!(p, b.len());
        }
    }

    #[test]
    fn padded_and_overflowing_forms_are_refused() {
        let one_in_two_bytes = [0x81, 0x00];
        assert_eq!(read(&one_in_two_bytes, &mut 0), None);
        let zero_in_two_bytes = [0x80, 0x00];
        assert_eq!(read(&zero_in_two_bytes, &mut 0), None);
        let mut ten_bytes_with_bits_beyond_64 = vec![0xff; 9];
        ten_bytes_with_bits_beyond_64.push(0x03);
        assert_eq!(read(&ten_bytes_with_bits_beyond_64, &mut 0), None);
        let mut eleven_bytes = vec![0x80; 10];
        eleven_bytes.push(0x01);
        assert_eq!(read(&eleven_bytes, &mut 0), None);
        let cut_off = [0x80];
        assert_eq!(read(&cut_off, &mut 0), None);
        assert_eq!(read(&[], &mut 0), None);
    }
}

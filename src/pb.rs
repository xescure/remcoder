#[derive(Clone, Copy, Debug)]
pub enum Val<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed32(u32),
    Fixed64(u64),
}

impl<'a> Val<'a> {
    pub fn i32(self) -> Option<i32> {
        match self {
            Val::Varint(v) => Some(v as i32),
            _ => None,
        }
    }
    pub fn bytes(self) -> Option<&'a [u8]> {
        match self {
            Val::Bytes(b) => Some(b),
            _ => None,
        }
    }
    pub fn f32(self) -> Option<f32> {
        match self {
            Val::Fixed32(v) => Some(f32::from_bits(v)),
            _ => None,
        }
    }
    pub fn string(self) -> Option<String> {
        self.bytes()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }
}

pub fn varint(b: &[u8], p: &mut usize) -> Option<u64> {
    let mut r = 0u64;
    let mut s = 0;
    loop {
        let x = *b.get(*p)?;
        *p += 1;
        r |= u64::from(x & 0x7f) << s;
        if x < 0x80 {
            return Some(r);
        }
        s += 7;
        if s > 63 {
            return None;
        }
    }
}

pub struct Fields<'a> {
    b: &'a [u8],
    p: usize,
}

pub fn fields(b: &[u8]) -> Fields<'_> {
    Fields { b, p: 0 }
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u32, Val<'a>);
    fn next(&mut self) -> Option<Self::Item> {
        if self.p >= self.b.len() {
            return None;
        }
        let tag = varint(self.b, &mut self.p)?;
        let field = (tag >> 3) as u32;
        let val = match tag & 7 {
            0 => Val::Varint(varint(self.b, &mut self.p)?),
            1 => {
                let v = self.b.get(self.p..self.p + 8)?;
                self.p += 8;
                Val::Fixed64(u64::from_le_bytes(v.try_into().ok()?))
            }
            2 => {
                let l = varint(self.b, &mut self.p)? as usize;
                let v = self.b.get(self.p..self.p.checked_add(l)?)?;
                self.p += l;
                Val::Bytes(v)
            }
            5 => {
                let v = self.b.get(self.p..self.p + 4)?;
                self.p += 4;
                Val::Fixed32(u32::from_le_bytes(v.try_into().ok()?))
            }
            _ => return None,
        };
        Some((field, val))
    }
}

pub fn push_packed_or_unpacked_i32(out: &mut Vec<i32>, v: Val<'_>) {
    match v {
        Val::Varint(x) => out.push(x as i32),
        Val::Bytes(b) => {
            let mut p = 0;
            while p < b.len() {
                match varint(b, &mut p) {
                    Some(x) => out.push(x as i32),
                    None => break,
                }
            }
        }
        _ => {}
    }
}

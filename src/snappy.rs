use crate::columns::{ColumnReader, ColumnWriter, Columns, JoinError, Layer, SplitError};
use crate::varint;

const BLOCK_SIZE: usize = 1 << 16;
const MAX_HASH_TABLE_SIZE: usize = 1 << 15;
const MIN_HASH_TABLE_SIZE: usize = 1 << 8;
const INPUT_MARGIN_BYTES: usize = 15;
const CRC32C_POLYNOMIAL_REVERSED: u32 = 0x82f6_3b78;

const CRC32C_TABLES: [[u32; 256]; 4] = {
    let mut t = [[0u32; 256]; 4];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 {
                c >> 1 ^ CRC32C_POLYNOMIAL_REVERSED
            } else {
                c >> 1
            };
            bit += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut k = 1;
    while k < 4 {
        let mut i = 0;
        while i < 256 {
            t[k][i] = t[k - 1][i] >> 8 ^ t[0][(t[k - 1][i] & 0xff) as usize];
            i += 1;
        }
        k += 1;
    }
    t
};

fn crc32c_u32(x: u32) -> u32 {
    CRC32C_TABLES[3][(x & 0xff) as usize]
        ^ CRC32C_TABLES[2][(x >> 8 & 0xff) as usize]
        ^ CRC32C_TABLES[1][(x >> 16 & 0xff) as usize]
        ^ CRC32C_TABLES[0][(x >> 24) as usize]
}

fn load32(b: &[u8], p: usize) -> u32 {
    u32::from_le_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]])
}

pub fn compress(raw: &[u8], out: &mut Vec<u8>) {
    varint::write(out, raw.len() as u64);
    for block in raw.chunks(BLOCK_SIZE) {
        compress_fragment(block, out);
    }
}

fn calculate_table_size(input_len: usize) -> usize {
    let mut entries = MIN_HASH_TABLE_SIZE;
    while entries < MAX_HASH_TABLE_SIZE && entries < input_len {
        entries <<= 1;
    }
    entries
}

fn compress_fragment(b: &[u8], out: &mut Vec<u8>) {
    let entries = calculate_table_size(b.len());
    let byte_offset_mask = 2 * (entries as u32 - 1);
    let hash =
        |p: usize| ((crc32c_u32(load32(b, p) ^ byte_offset_mask) & byte_offset_mask) >> 1) as usize;
    let mut table = vec![0u16; entries];

    let end = b.len();
    let mut written = 0;
    if end >= INPUT_MARGIN_BYTES {
        let limit = end - INPUT_MARGIN_BYTES;
        let mut ip = 1;
        'block: loop {
            let mut skip = 32u32;
            let mut candidate;
            loop {
                let step = (skip >> 5) as usize;
                skip += step as u32;
                if ip + step > limit {
                    break 'block;
                }
                let h = hash(ip);
                candidate = usize::from(table[h]);
                table[h] = ip as u16;
                if load32(b, ip) == load32(b, candidate) {
                    break;
                }
                ip += step;
            }
            emit_literal(&b[written..ip], out);
            loop {
                let mut len = 4;
                while ip + len < end && b[candidate + len] == b[ip + len] {
                    len += 1;
                }
                emit_copy(ip - candidate, len, out);
                ip += len;
                written = ip;
                if ip >= limit {
                    break 'block;
                }
                table[hash(ip - 1)] = (ip - 1) as u16;
                let h = hash(ip);
                candidate = usize::from(table[h]);
                table[h] = ip as u16;
                if load32(b, ip) != load32(b, candidate) {
                    break;
                }
            }
            ip += 1;
        }
    }
    if written < end {
        emit_literal(&b[written..], out);
    }
}

fn emit_literal(literal: &[u8], out: &mut Vec<u8>) {
    let n = literal.len() - 1;
    if n < 60 {
        out.push((n as u8) << 2);
    } else {
        let bytes = if n < 1 << 8 { 1 } else { 2 };
        out.push((59 + bytes as u8) << 2);
        out.extend_from_slice(&(n as u16).to_le_bytes()[..bytes]);
    }
    out.extend_from_slice(literal);
}

fn emit_copy(offset: usize, mut len: usize, out: &mut Vec<u8>) {
    while len >= 68 {
        emit_copy_up_to_64(offset, 64, out);
        len -= 64;
    }
    if len > 64 {
        emit_copy_up_to_64(offset, 60, out);
        len -= 60;
    }
    emit_copy_up_to_64(offset, len, out);
}

fn emit_copy_up_to_64(offset: usize, len: usize, out: &mut Vec<u8>) {
    if len < 12 && offset < 2048 {
        out.push(1 | ((len - 4) as u8) << 2 | ((offset >> 8) as u8) << 5);
        out.push(offset as u8);
    } else {
        out.push(2 | ((len - 1) as u8) << 2);
        out.extend_from_slice(&(offset as u16).to_le_bytes());
    }
}

pub mod column {
    use crate::columns::{ColumnKey, Layer};

    pub const STORAGE: ColumnKey = ColumnKey::new(Layer::Snappy, 0);
    pub const PREAMBLES: ColumnKey = ColumnKey::new(Layer::Snappy, 1);
    pub const TAGS: ColumnKey = ColumnKey::new(Layer::Snappy, 2);
    pub const OFFSETS: ColumnKey = ColumnKey::new(Layer::Snappy, 3);
    pub const KEPT_RAW: ColumnKey = ColumnKey::new(Layer::Snappy, 4);
    pub const KEPT_RAW_LEN: ColumnKey = ColumnKey::new(Layer::Snappy, 5);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Storage {
    KeptRaw,
    SideInfo,
    Recompressed,
}

impl Storage {
    pub const fn code(self) -> u64 {
        match self {
            Storage::KeptRaw => 0,
            Storage::SideInfo => 1,
            Storage::Recompressed => 2,
        }
    }

    pub fn from_code(code: u64) -> Option<Storage> {
        [Storage::KeptRaw, Storage::SideInfo, Storage::Recompressed]
            .into_iter()
            .find(|storage| storage.code() == code)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Side {
    pub preamble: Vec<u8>,
    pub tags: Vec<u8>,
    pub offsets: Vec<u8>,
}

impl Side {
    pub fn write(&self, columns: &mut dyn ColumnWriter) -> Result<(), SplitError> {
        columns.push_bytes(column::PREAMBLES, &self.preamble)?;
        columns.push_bytes(column::TAGS, &self.tags)?;
        columns.push_bytes(column::OFFSETS, &self.offsets)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Unwrapped<'a> {
    Recompressed(Vec<u8>),
    SideInfo(Vec<u8>, Side),
    KeptRaw(&'a [u8]),
}

impl Unwrapped<'_> {
    pub const fn storage(&self) -> Storage {
        match self {
            Unwrapped::Recompressed(_) => Storage::Recompressed,
            Unwrapped::SideInfo(..) => Storage::SideInfo,
            Unwrapped::KeptRaw(_) => Storage::KeptRaw,
        }
    }
}

pub fn unwrap(comp: &[u8]) -> Unwrapped<'_> {
    let Some((raw, side)) = split(comp) else {
        return Unwrapped::KeptRaw(comp);
    };
    let mut again = Vec::with_capacity(comp.len());
    compress(&raw, &mut again);
    if again == comp {
        return Unwrapped::Recompressed(raw);
    }
    let mut columns = Columns::default();
    let rebuilt = side
        .write(&mut columns)
        .ok()
        .and_then(|()| rewrap(&raw, &mut ColumnReader::new(&columns)).ok());
    if rebuilt.as_deref() == Some(comp) {
        Unwrapped::SideInfo(raw, side)
    } else {
        Unwrapped::KeptRaw(comp)
    }
}

const OFFSET_BYTES_BY_TAG_TYPE: [usize; 4] = [0, 1, 2, 4];

fn offset_len(tag: u8) -> usize {
    OFFSET_BYTES_BY_TAG_TYPE[usize::from(tag & 3)]
}

fn preamble(b: &[u8]) -> Option<(usize, usize)> {
    let mut v = 0u64;
    for (i, &x) in b.iter().take(5).enumerate() {
        v |= u64::from(x & 0x7f) << (7 * i);
        if x < 0x80 {
            return (v <= u64::from(u32::MAX)).then_some((v as usize, i + 1));
        }
    }
    None
}

fn literal_extra(tag: u8) -> usize {
    usize::from(tag >> 2).saturating_sub(59)
}

fn literal_len(tag: u8, extra: &[u8]) -> Option<usize> {
    match extra.len() {
        0 => Some(usize::from(tag >> 2) + 1),
        _ => le(extra).checked_add(1),
    }
}

fn le(b: &[u8]) -> usize {
    b.iter().rev().fold(0, |v, &x| v << 8 | usize::from(x))
}

fn copy_len(tag: u8) -> usize {
    match tag & 3 {
        1 => usize::from(tag >> 2 & 7) + 4,
        _ => usize::from(tag >> 2) + 1,
    }
}

fn split(comp: &[u8]) -> Option<(Vec<u8>, Side)> {
    let (n, mut p) = preamble(comp)?;
    let mut side = Side {
        preamble: comp[..p].to_vec(),
        ..Side::default()
    };
    let mut raw = Vec::with_capacity(n.min(8 * comp.len()));
    while p < comp.len() {
        let tag = comp[p];
        if tag & 3 == 0 {
            let extra = comp.get(p + 1..p + 1 + literal_extra(tag))?;
            let len = literal_len(tag, extra)?;
            side.tags.push(tag);
            side.tags.extend_from_slice(extra);
            p += 1 + extra.len();
            raw.extend_from_slice(comp.get(p..p.checked_add(len)?)?);
            p += len;
        } else {
            let offset_bytes = comp.get(p + 1..p + 1 + offset_len(tag))?;
            let offset = match tag & 3 {
                1 => usize::from(tag >> 5) << 8 | usize::from(offset_bytes[0]),
                _ => le(offset_bytes),
            };
            if offset == 0 || offset > raw.len() {
                return None;
            }
            side.tags.push(tag);
            side.offsets.extend_from_slice(offset_bytes);
            p += 1 + offset_bytes.len();
            let from = raw.len() - offset;
            for i in 0..copy_len(tag) {
                raw.push(raw[from + i]);
            }
        }
        if raw.len() > n {
            return None;
        }
    }
    (raw.len() == n).then_some((raw, side))
}

pub fn rewrap(raw: &[u8], columns: &mut ColumnReader<'_>) -> Result<Vec<u8>, JoinError> {
    let bad = |reason: &str| JoinError::invalid(Layer::Snappy, reason);
    let mut out = Vec::with_capacity(raw.len() + raw.len() / 6 + 32);
    loop {
        let byte = columns.bytes(column::PREAMBLES, 1)?[0];
        out.push(byte);
        if byte < 0x80 {
            break;
        }
        if out.len() == 5 {
            return Err(bad("preamble longer than 5 bytes"));
        }
    }
    let (n, _) = preamble(&out).ok_or_else(|| bad("preamble above 32 bits"))?;
    if n != raw.len() {
        return Err(bad("preamble does not state the length of the data"));
    }
    let mut done = 0;
    while done < n {
        let tag = columns.bytes(column::TAGS, 1)?[0];
        out.push(tag);
        let len = if tag & 3 == 0 {
            let extra = columns.bytes(column::TAGS, literal_extra(tag))?;
            out.extend_from_slice(extra);
            let len = literal_len(tag, extra).ok_or_else(|| bad("literal length overflows"))?;
            let end = done.checked_add(len).filter(|&end| end <= n);
            let end = end.ok_or_else(|| bad("literal runs past the data"))?;
            out.extend_from_slice(&raw[done..end]);
            len
        } else {
            out.extend_from_slice(columns.bytes(column::OFFSETS, offset_len(tag))?);
            copy_len(tag)
        };
        done += len;
    }
    if done == n {
        Ok(out)
    } else {
        Err(bad("elements run past the data"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn copy1(len: u8) -> u8 {
        (len - 4) << 2 | 1
    }

    fn round_trip(comp: &[u8], expect_raw: &[u8]) -> Side {
        let (raw, side) = split(comp).expect("stream should parse");
        assert_eq!(raw, expect_raw);
        assert_eq!(
            snap::raw::Decoder::new().decompress_vec(comp).unwrap(),
            expect_raw
        );
        let mut columns = Columns::default();
        side.write(&mut columns).unwrap();
        let mut reader = ColumnReader::new(&columns);
        assert_eq!(rewrap(&raw, &mut reader).unwrap(), comp);
        reader.finish().unwrap();
        match unwrap(comp) {
            Unwrapped::Recompressed(raw) | Unwrapped::SideInfo(raw, _) => {
                assert_eq!(raw, expect_raw);
            }
            Unwrapped::KeptRaw(_) => panic!("a valid stream was kept raw"),
        }
        side
    }

    fn refused(problem: &str, comp: &[u8]) {
        assert_eq!(split(comp), None, "{problem}: stream should be refused");
        assert!(
            snap::raw::Decoder::new().decompress_vec(comp).is_err(),
            "{problem}: snap accepts it"
        );
        assert_eq!(unwrap(comp), Unwrapped::KeptRaw(comp), "{problem}");
    }

    #[test]
    fn empty_stream() {
        round_trip(&[0x00], b"");
    }

    #[test]
    fn short_literal() {
        round_trip(&[5, 4 << 2, b'h', b'e', b'l', b'l', b'o'], b"hello");
    }

    #[test]
    fn every_copy_form_in_its_usual_place() {
        let preamble: [u8; 1] = [20];
        let literal_of_8 = [7 << 2];
        let one_byte_offset_length_5_offset_8 = [copy1(5), 8];
        let two_byte_offset_length_3_offset_13 = [(3 - 1) << 2 | 2, 13, 0];
        let four_byte_offset_length_4_offset_4 = [(4 - 1) << 2 | 3, 4, 0, 0, 0];
        let comp = [
            &preamble[..],
            &literal_of_8,
            b"abcdefgh",
            &one_byte_offset_length_5_offset_8,
            &two_byte_offset_length_3_offset_13,
            &four_byte_offset_length_4_offset_4,
        ]
        .concat();
        let side = round_trip(&comp, b"abcdefghabcdeabceabc");
        assert_eq!(side.preamble, [20]);
        assert_eq!(side.tags, [7 << 2, copy1(5), 2 << 2 | 2, 3 << 2 | 3]);
        assert_eq!(side.offsets, [8, 13, 0, 4, 0, 0, 0]);
    }

    #[test]
    fn tag_forms_a_compressor_would_not_choose() {
        let preamble_23_padded_to_three_bytes: [u8; 3] = [0x80 | 23, 0x80, 0x00];
        let literal_of_3_with_one_length_byte = [60 << 2, 2, b'x', b'y', b'z'];
        let literal_of_2_with_two_length_bytes = [61 << 2, 1, 0, b'p', b'q'];
        let literal_of_1_with_three_length_bytes = [62 << 2, 0, 0, 0, b'r'];
        let literal_of_1_with_four_length_bytes = [63 << 2, 0, 0, 0, 0, b's'];
        let two_byte_offset_where_one_would_do = [(4 - 1) << 2 | 2, 7, 0];
        let four_byte_offset_where_one_would_do = [(6 - 1) << 2 | 3, 3, 0, 0, 0];
        let two_literals_in_a_row = [0, b'!', 0, b'?'];
        let length_4_from_offset_1 = [(4 - 1) << 2 | 2, 1, 0];
        let comp = [
            &preamble_23_padded_to_three_bytes[..],
            &literal_of_3_with_one_length_byte,
            &literal_of_2_with_two_length_bytes,
            &literal_of_1_with_three_length_bytes,
            &literal_of_1_with_four_length_bytes,
            &two_byte_offset_where_one_would_do,
            &four_byte_offset_where_one_would_do,
            &two_literals_in_a_row,
            &length_4_from_offset_1,
        ]
        .concat();
        round_trip(&comp, b"xyzpqrsxyzpyzpyzp!?????");
    }

    #[test]
    fn a_copy_past_the_stated_length_is_refused() {
        refused(
            "copy past the stated length",
            &[17, 0, b'a', (64 - 1) << 2 | 2, 1, 0],
        );
    }

    #[test]
    fn overlapping_copies_repeat_their_own_output() {
        let comp = [
            14,
            0,
            b'a',
            copy1(5),
            1,
            1 << 2,
            b'x',
            b'y',
            (6 - 1) << 2 | 2,
            2,
            0,
        ];
        round_trip(&comp, b"aaaaaaxyxyxyxy");
    }

    #[test]
    fn long_literal_and_maximum_copy() {
        let data: Vec<u8> = (0..70_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
        let mut comp = Vec::new();
        crate::varint::write(&mut comp, data.len() as u64 + 64);
        let literal_of_70_000_in_three_length_bytes = [62 << 2, 0x6f, 0x11, 0x01];
        let copy_of_64_from_offset_70_000 = [63 << 2 | 3, 0x70, 0x11, 0x01, 0x00];
        comp.extend_from_slice(&literal_of_70_000_in_three_length_bytes);
        comp.extend_from_slice(&data);
        comp.extend_from_slice(&copy_of_64_from_offset_70_000);
        let mut expect = data.clone();
        expect.extend_from_slice(&data[..64]);
        round_trip(&comp, &expect);
    }

    #[test]
    fn broken_streams_are_refused() {
        refused("no preamble", &[]);
        refused(
            "preamble longer than 5 bytes",
            &[0x80, 0x80, 0x80, 0x80, 0x80, 0x00],
        );
        refused("preamble above 32 bits", &[0xff, 0xff, 0xff, 0xff, 0x1f]);
        refused("ends before the stated length", &[3, 0, b'a']);
        refused("runs past the stated length", &[1, 1 << 2, b'a', b'b']);
        refused("data after a complete empty stream", &[0, 0, b'a']);
        refused("literal cut off", &[5, 4 << 2, b'a', b'b']);
        refused("literal length byte missing", &[5, 60 << 2]);
        refused("copy offset byte missing", &[5, 0, b'a', copy1(4)]);
        refused("offset zero", &[5, 0, b'a', copy1(4), 0]);
        refused("offset before the start", &[5, 0, b'a', copy1(4), 2]);
        refused("copy with nothing before it", &[4, copy1(4), 1]);
    }

    #[test]
    fn streams_follow_each_other_in_the_columns() {
        let streams: [&[u8]; 3] = [
            &[6, 1 << 2, b'a', b'b', copy1(4), 2],
            &[0],
            &[3, 2 << 2, b'x', b'y', b'z'],
        ];
        let mut columns = Columns::default();
        let mut raws = Vec::new();
        for stream in streams {
            let (raw, side) = split(stream).unwrap();
            side.write(&mut columns).unwrap();
            raws.push(raw);
        }
        assert_eq!(raws, [&b"ababab"[..], b"", b"xyz"]);
        let mut reader = ColumnReader::new(&columns);
        for (stream, raw) in streams.iter().zip(&raws) {
            assert_eq!(rewrap(raw, &mut reader).unwrap(), *stream);
        }
        reader.finish().unwrap();
    }

    #[test]
    fn rewrap_refuses_what_does_not_fit_together() {
        let (raw, side) = split(&[6, 1 << 2, b'a', b'b', copy1(4), 2]).unwrap();
        let rewrap_with = |raw: &[u8], side: &Side| {
            let mut columns = Columns::default();
            side.write(&mut columns).unwrap();
            rewrap(raw, &mut ColumnReader::new(&columns))
        };
        assert!(rewrap_with(&raw, &side).is_ok());
        assert!(matches!(
            rewrap_with(&raw[..5], &side),
            Err(JoinError::Invalid { .. })
        ));
        assert!(matches!(
            rewrap_with(b"abababab", &side),
            Err(JoinError::Invalid { .. })
        ));
        let cut = |f: fn(&mut Side)| {
            let mut side = Side {
                preamble: side.preamble.clone(),
                tags: side.tags.clone(),
                offsets: side.offsets.clone(),
            };
            f(&mut side);
            side
        };
        assert_eq!(
            rewrap_with(&raw, &cut(|s| s.preamble.clear())),
            Err(JoinError::Exhausted(column::PREAMBLES))
        );
        assert_eq!(
            rewrap_with(&raw, &cut(|s| s.tags.truncate(1))),
            Err(JoinError::Exhausted(column::TAGS))
        );
        assert_eq!(
            rewrap_with(&raw, &cut(|s| s.offsets.clear())),
            Err(JoinError::Exhausted(column::OFFSETS))
        );
        assert!(matches!(
            rewrap_with(&raw, &cut(|s| s.tags[0] = 20 << 2)),
            Err(JoinError::Invalid { .. })
        ));
    }

    #[test]
    fn unwrap_picks_the_cheapest_storage_that_restores() {
        let text = b"tick tock tick tock tick tock tick tock, said the clock";
        let mut own = Vec::new();
        compress(text, &mut own);
        assert_eq!(unwrap(&own), Unwrapped::Recompressed(text.to_vec()));
        let other = [6, 1 << 2, b'a', b'b', copy1(4), 2];
        assert!(matches!(unwrap(&other), Unwrapped::SideInfo(raw, _) if raw == b"ababab"));
        assert_eq!(unwrap(b"\xff\xff"), Unwrapped::KeptRaw(b"\xff\xff"));
        for storage in [Storage::KeptRaw, Storage::SideInfo, Storage::Recompressed] {
            assert_eq!(Storage::from_code(storage.code()), Some(storage));
        }
        assert_eq!(Storage::from_code(3), None);
    }

    fn samples() -> Vec<Vec<u8>> {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut samples = vec![vec![], vec![1], vec![7; 14], vec![7; 15], vec![7; 16]];
        for round in 0..200 {
            let target = match round % 20 {
                0 => 200_000,
                1 => (next() % 40) as usize,
                _ => (next() % 5000) as usize,
            };
            let mut data = Vec::new();
            while data.len() < target {
                let n = (next() % 300) as usize + 1;
                match next() % 4 {
                    0 => data.extend((0..n).map(|_| next() as u8)),
                    1 => data.extend(std::iter::repeat_n(next() as u8, n)),
                    _ if !data.is_empty() => {
                        let from = (next() as usize) % data.len();
                        for i in 0..n {
                            data.push(data[from + i % (data.len() - from)]);
                        }
                    }
                    _ => {}
                }
            }
            samples.push(data);
        }
        samples
    }

    #[test]
    fn agrees_with_the_snap_crate() {
        for data in samples() {
            let comp = snap::raw::Encoder::new().compress_vec(&data).unwrap();
            round_trip(&comp, &data);
        }
    }

    #[test]
    fn compress_writes_valid_streams() {
        for data in samples() {
            let mut comp = Vec::new();
            compress(&data, &mut comp);
            round_trip(&comp, &data);
        }
    }

    #[test]
    fn compress_appends_and_does_not_look_at_earlier_output() {
        let mut alone = Vec::new();
        compress(b"abcabcabcabcabcabcabcabcabcabc", &mut alone);
        let mut after = b"earlier".to_vec();
        compress(b"abcabcabcabcabcabcabcabcabcabc", &mut after);
        assert_eq!(&after[..7], b"earlier");
        assert_eq!(&after[7..], alone);
    }

    fn golden_sample(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state >> 33
        };
        let mut out: Vec<u8> = Vec::new();
        while out.len() < len {
            let r = next();
            match r % 4 {
                0 => {
                    let n = (r >> 8) % 20 + 1;
                    out.extend(std::iter::repeat_n((r >> 2) as u8, n as usize));
                }
                1 if out.is_empty() => {}
                1 => {
                    let n = (r >> 8) % 60 + 4;
                    let from = ((r >> 16) % out.len() as u64) as usize;
                    for i in 0..n as usize {
                        out.push(out[from + i]);
                    }
                }
                _ => {
                    let n = (r >> 8) % 12 + 1;
                    out.extend((0..n).map(|_| next() as u8));
                }
            }
        }
        out.truncate(len);
        out
    }

    #[test]
    fn compress_matches_google_snappy_1_2_2_built_with_sse4_2() {
        use sha2::{Digest, Sha256};
        const PLAIN_X86_64_BUILD_SHA_START: &str = "9f273d45c5fc4e18";
        const GOLDEN: [(usize, usize, &str); 19] = [
            (0, 1, "6e340b9cffb37a98"),
            (1, 3, "2bd397c14f9ae2e9"),
            (14, 16, "256dcb1b045cba0c"),
            (15, 17, "b43a0879e4ed70e9"),
            (16, 18, "d390a54613336d0f"),
            (17, 6, "5bde2a4486ae45a2"),
            (100, 24, "3d8e6f4d77c55d91"),
            (255, 131, "ad2486638bad2125"),
            (256, 138, "beac82adfcf560bc"),
            (257, 72, "eaee9d2b5df8db07"),
            (1000, 425, "b3470ac479918d79"),
            (4096, 1726, "2ded1a45150ca2ee"),
            (16384, 7021, "4ba8ed413cf01643"),
            (32768, 13818, "28e0103ee500eacb"),
            (32769, 13770, "392df2bc7abdb5f5"),
            (65535, 28252, "22d53a348f1baa35"),
            (65536, 28244, "e53ebec62ba94f7e"),
            (65537, 28186, "5b30c1eb06076020"),
            (200_000, 105_118, "4b8aa8b3f07f55a1"),
        ];
        let hex = |bytes: &[u8]| -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() };
        let mut all = Vec::new();
        for (len, compressed_len, sha_start) in GOLDEN {
            let raw = golden_sample(len, 0x5eed_0000 + len as u64);
            let mut comp = Vec::new();
            compress(&raw, &mut comp);
            assert_eq!(comp.len(), compressed_len, "input of {len} bytes");
            let sha = hex(&Sha256::digest(&comp));
            assert!(sha.starts_with(sha_start), "input of {len} bytes: {sha}");
            all.extend_from_slice(&comp);
        }
        let sha_of_all = hex(&Sha256::digest(&all));
        assert_eq!(
            sha_of_all,
            "c2f66a52c9f416dece8110004ff27de6732e22952044c827a1f8af82f0bbe2d6"
        );
        assert!(!sha_of_all.starts_with(PLAIN_X86_64_BUILD_SHA_START));
    }

    #[test]
    fn crc_tables_are_crc32c() {
        let mut crc = !0u32;
        for &byte in b"123456789" {
            crc = CRC32C_TABLES[0][((crc ^ u32::from(byte)) & 0xff) as usize] ^ crc >> 8;
        }
        assert_eq!(!crc, 0xe306_9283);
        let mut x = 0x9e37_79b9u32;
        for _ in 0..1000 {
            x = x.wrapping_mul(0x0019_660d).wrapping_add(0x3c6e_f35f);
            let mut c = x;
            for _ in 0..32 {
                c = if c & 1 != 0 {
                    c >> 1 ^ CRC32C_POLYNOMIAL_REVERSED
                } else {
                    c >> 1
                };
            }
            assert_eq!(crc32c_u32(x), c);
        }
    }
}

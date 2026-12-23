use super::*;

const AS_BYTES_FORM: u64 = 0;
const SPLIT: u64 = 1;

const PARAM_HEADER_BYTES: usize = 7;

struct Param<'a> {
    hash: u32,
    kind: u8,
    extra: u8,
    value: &'a [u8],
}

fn parse(b: &[u8]) -> Option<Vec<Param<'_>>> {
    let mut out = Vec::new();
    let mut rest = b;
    while !rest.is_empty() {
        let (head, tail) = rest.split_first_chunk::<PARAM_HEADER_BYTES>()?;
        let [h0, h1, h2, h3, kind, size, extra] = *head;
        let (value, tail) = tail.split_at_checked(usize::from(size))?;
        out.push(Param {
            hash: u32::from_le_bytes([h0, h1, h2, h3]),
            kind,
            extra,
            value,
        });
        rest = tail;
    }
    Some(out)
}

fn key(top: Top, at: Path) -> ColumnKey {
    keys::key(Kind::Param, top, at)
}

fn param_count_path(at: Path) -> Path {
    at.field(0x4400_0000)
}

fn param_hashes_path(at: Path) -> Path {
    at.field(0x4400_0001)
}

fn param_path(at: Path, hash: u32) -> Path {
    at.field(0x4400_0002).field(hash)
}

const KIND_FIELD: u32 = 0;
const SIZE_FIELD: u32 = 1;
const EXTRA_FIELD: u32 = 2;
const FIRST_WORD_FIELD: u32 = 3;
const LEFTOVER_BYTES_FIELD: u32 = 100;

pub(super) fn split_packed_params(
    out: &mut dyn ColumnWriter,
    top: Top,
    at: Path,
    b: &[u8],
) -> Result<(), SplitError> {
    let Some(params) = parse(b) else {
        out.push_int(key(top, at), AS_BYTES_FORM)?;
        out.push_int(keys::key(Kind::Len, top, at), b.len() as u64)?;
        return out.push_bytes(keys::key(Kind::Bytes, top, at), b);
    };
    out.push_int(key(top, at), SPLIT)?;
    out.push_int(key(top, param_count_path(at)), params.len() as u64)?;
    for p in &params {
        out.push_int(key(top, param_hashes_path(at)), u64::from(p.hash))?;
        let base = param_path(at, p.hash);
        out.push_int(key(top, base.field(KIND_FIELD)), u64::from(p.kind))?;
        out.push_int(key(top, base.field(SIZE_FIELD)), p.value.len() as u64)?;
        out.push_int(key(top, base.field(EXTRA_FIELD)), u64::from(p.extra))?;
        let (words, leftover) = p.value.as_chunks::<4>();
        for (i, w) in (FIRST_WORD_FIELD..).zip(words) {
            let w = u32::from_le_bytes(*w);
            out.push_int(key(top, base.field(i)), u64::from(w))?;
        }
        if !leftover.is_empty() {
            let mut le = [0u8; 8];
            le[..leftover.len()].copy_from_slice(leftover);
            out.push_int(
                key(top, base.field(LEFTOVER_BYTES_FIELD)),
                u64::from_le_bytes(le),
            )?;
        }
    }
    Ok(())
}

fn bad(what: &'static str) -> JoinError {
    JoinError::invalid(Layer::Message, what)
}

fn byte(v: u64) -> Result<u8, JoinError> {
    u8::try_from(v).map_err(|_| bad("sound parameter byte"))
}

pub(super) fn join_packed_params(
    cols: &mut ColumnReader<'_>,
    top: Top,
    at: Path,
) -> Result<Vec<u8>, JoinError> {
    match cols.int(key(top, at))? {
        AS_BYTES_FORM => {
            let n = usize::try_from(cols.int(keys::key(Kind::Len, top, at))?)
                .map_err(|_| bad("length"))?;
            Ok(cols.bytes(keys::key(Kind::Bytes, top, at), n)?.to_vec())
        }
        SPLIT => {
            let n = cols.int(key(top, param_count_path(at)))?;
            let mut out = Vec::new();
            for _ in 0..n {
                let hash = u32::try_from(cols.int(key(top, param_hashes_path(at)))?)
                    .map_err(|_| bad("sound parameter hash"))?;
                let base = param_path(at, hash);
                let kind = byte(cols.int(key(top, base.field(KIND_FIELD)))?)?;
                let size = byte(cols.int(key(top, base.field(SIZE_FIELD)))?)?;
                let extra = byte(cols.int(key(top, base.field(EXTRA_FIELD)))?)?;
                out.extend_from_slice(&hash.to_le_bytes());
                out.extend_from_slice(&[kind, size, extra]);
                let size = usize::from(size);
                for i in (FIRST_WORD_FIELD..).take(size / 4) {
                    let w = u32::try_from(cols.int(key(top, base.field(i)))?)
                        .map_err(|_| bad("sound parameter word"))?;
                    out.extend_from_slice(&w.to_le_bytes());
                }
                if size % 4 != 0 {
                    let leftover = cols.int(key(top, base.field(LEFTOVER_BYTES_FIELD)))?;
                    out.extend_from_slice(&leftover.to_le_bytes()[..size % 4]);
                }
            }
            Ok(out)
        }
        _ => Err(bad("sound parameter form")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::columns::Columns;

    #[test]
    fn params_rebuild_exactly() {
        let mut b = Vec::new();
        b.extend_from_slice(&[0x3a, 0x1c, 0xae, 0x7e, 8, 4, 0]);
        b.extend_from_slice(&69f32.to_le_bytes());
        b.extend_from_slice(&[0x2b, 0xc6, 0xaa, 0xff, 16, 2, 0, 0x78, 0]);
        b.extend_from_slice(&[1, 2, 3, 4, 9, 7, 5, 1, 2, 3, 4, 5, 6, 7]);
        let cut = &b[..b.len() - 1];
        let top = Top::Message(208);
        let mut cols = Columns::default();
        for v in [&b[..], cut, &[][..]] {
            split_packed_params(&mut cols, top, Path::ROOT, v).unwrap_or_default();
        }
        let mut reader = ColumnReader::new(&cols);
        for v in [&b[..], cut, &[][..]] {
            let got = join_packed_params(&mut reader, top, Path::ROOT);
            assert_eq!(got.ok().as_deref(), Some(v));
        }
        assert!(reader.finish().is_ok());
        let forms = cols.0.get(&key(top, Path::ROOT));
        assert_eq!(
            forms,
            Some(&crate::columns::Column::Ints(vec![
                SPLIT,
                AS_BYTES_FORM,
                SPLIT
            ]))
        );
    }
}

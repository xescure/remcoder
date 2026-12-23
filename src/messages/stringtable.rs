use super::bits::{Reader, Writer, read_ubitvar, read_varint8};
use super::*;

pub(super) const UPDATE: u32 = 45;
const CREATE: u32 = 44;
const CLEAR_ALL: u32 = 51;
pub(super) const MODELLED_FORM: u64 = 3;

const TOP: Top = Top::Message(UPDATE);
const PLAIN_VALUE_SIZE_BITS: usize = 17;
const MODIFIER_TABLE: &[u8] = b"ActiveModifiers";
const MODIFIER_ENTRY: &str = "CModifierTableEntry";

const CREATE_NAME_FIELD: u32 = 1;
const CREATE_FIXED_SIZE_FIELD: u32 = 3;
const CREATE_SIZE_BITS_FIELD: u32 = 5;
const CREATE_FLAGS_FIELD: u32 = 6;
const CREATE_UBITVAR_SIZES_FIELD: u32 = 10;
const COMPRESSIBLE_FLAG: u64 = 1;

#[derive(Debug)]
struct Table {
    columns_path: Path,
    fixed_value_bits: Option<usize>,
    values_carry_compressed_bit: bool,
    ubitvar_sizes: bool,
    holds_modifier_entries: bool,
    last_value_at_index: BTreeMap<i64, Vec<u8>>,
}

#[derive(Debug, Default)]
pub(super) struct TablesInCreationOrder(Vec<Option<Table>>);

fn name_path(name: &[u8]) -> Path {
    name.chunks(4).fold(Path::ROOT.field(0x4300_0000), |p, c| {
        let mut word = [0u8; 4];
        word[..c.len()].copy_from_slice(c);
        p.field(u32::from_le_bytes(word))
    })
}

fn table_of(payload: &[u8]) -> Option<Table> {
    let mut name = None;
    let (mut fixed, mut size_bits, mut flags, mut varint) = (0, 0, 0, 0);
    for f in wire::read_message(payload).ok()? {
        match (f.number, f.value) {
            (CREATE_NAME_FIELD, Value::Len(s)) => name = Some(s),
            (CREATE_FIXED_SIZE_FIELD, Value::Varint(v)) => fixed = v,
            (CREATE_SIZE_BITS_FIELD, Value::Varint(v)) => size_bits = v,
            (CREATE_FLAGS_FIELD, Value::Varint(v)) => flags = v,
            (CREATE_UBITVAR_SIZES_FIELD, Value::Varint(v)) => varint = v,
            _ => {}
        }
    }
    let name = name?;
    Some(Table {
        columns_path: name_path(name),
        fixed_value_bits: match fixed {
            0 => None,
            _ => Some(usize::try_from(size_bits).ok().filter(|&b| b <= 32)?),
        },
        values_carry_compressed_bit: flags & COMPRESSIBLE_FLAG != 0,
        ubitvar_sizes: varint != 0,
        holds_modifier_entries: name == MODIFIER_TABLE,
        last_value_at_index: BTreeMap::new(),
    })
}

impl TablesInCreationOrder {
    pub(super) fn observe(&mut self, kind: u32, payload: &[u8]) {
        match kind {
            CREATE => self.0.push(table_of(payload)),
            CLEAR_ALL => self.0.clear(),
            _ => {}
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Key {
    None,
    Plain(Vec<u8>),
    PrefixFromHistory {
        places_back: u32,
        prefix_len: u32,
        suffix: Vec<u8>,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum Val {
    None,
    Fixed(u32),
    Bytes { compressed: bool, data: Vec<u8> },
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    jump: Option<u32>,
    key: Key,
    val: Val,
}

#[derive(Debug, PartialEq, Eq)]
struct Update {
    entries: Vec<Entry>,
    tail_bits: usize,
    tail: Vec<u8>,
}

fn next_index(index: i64, jump: Option<u32>) -> i64 {
    match jump {
        None => index + 1,
        Some(v) => i64::from(v) + 1,
    }
}

fn read_string(r: &mut Reader<'_>) -> Option<Vec<u8>> {
    let mut s = Vec::new();
    loop {
        match r.bits(8)? {
            0 => return Some(s),
            c => s.push(c as u8),
        }
    }
}

fn read_entry(r: &mut Reader<'_>, t: &Table) -> Option<Entry> {
    let jump = match r.bits(1)? {
        1 => None,
        _ => Some(read_varint8(r)?.ok()?),
    };
    let key = match r.bits(1)? {
        0 => Key::None,
        _ => match r.bits(1)? {
            0 => Key::Plain(read_string(r)?),
            _ => Key::PrefixFromHistory {
                places_back: r.bits(5)?,
                prefix_len: r.bits(5)?,
                suffix: read_string(r)?,
            },
        },
    };
    let val = match (r.bits(1)?, t.fixed_value_bits) {
        (0, _) => Val::None,
        (_, Some(bits)) => Val::Fixed(r.bits(bits)?),
        (_, None) => {
            let compressed = t.values_carry_compressed_bit && r.bits(1)? == 1;
            let size = match t.ubitvar_sizes {
                true => read_ubitvar(r)?.ok()?,
                false => r.bits(PLAIN_VALUE_SIZE_BITS)?,
            };
            Val::Bytes {
                compressed,
                data: r.bytes(usize::try_from(size).ok()?)?,
            }
        }
    };
    Some(Entry { jump, key, val })
}

fn parse(data: &[u8], count: u64, t: &Table) -> Option<Update> {
    let mut r = Reader { b: data, pos: 0 };
    let entries = (0..count)
        .map(|_| read_entry(&mut r, t))
        .collect::<Option<Vec<_>>>()?;
    let tail_bits = r.left();
    let mut tail = Vec::new();
    while r.left() > 0 {
        tail.push(r.bits(r.left().min(8))? as u8);
    }
    Some(Update {
        entries,
        tail_bits,
        tail,
    })
}

fn put_string(w: &mut Writer, s: &[u8]) {
    w.put_bytes(s);
    w.put(0, 8);
}

fn write(u: &Update, t: &Table) -> Option<Vec<u8>> {
    let mut w = Writer::new();
    for e in &u.entries {
        match e.jump {
            None => w.put(1, 1),
            Some(v) => {
                w.put(0, 1);
                w.put_varint8(u64::from(v));
            }
        }
        match &e.key {
            Key::None => w.put(0, 1),
            Key::Plain(s) => {
                w.put(0b01, 2);
                put_string(&mut w, s);
            }
            Key::PrefixFromHistory {
                places_back,
                prefix_len,
                suffix,
            } => {
                w.put(0b11, 2);
                w.put(u64::from(*places_back), 5);
                w.put(u64::from(*prefix_len), 5);
                put_string(&mut w, suffix);
            }
        }
        match (&e.val, t.fixed_value_bits) {
            (Val::None, _) => w.put(0, 1),
            (Val::Fixed(v), Some(bits)) => {
                w.put(1, 1);
                w.put(u64::from(*v), bits);
            }
            (Val::Bytes { compressed, data }, None) => {
                w.put(1, 1);
                if t.values_carry_compressed_bit {
                    w.put(u64::from(*compressed), 1);
                }
                let n = u32::try_from(data.len()).ok()?;
                match t.ubitvar_sizes {
                    true => w.put_ubitvar(n),
                    false => w.put(u64::from(n), PLAIN_VALUE_SIZE_BITS),
                }
                w.put_bytes(data);
            }
            (Val::Fixed(_), None) | (Val::Bytes { .. }, Some(_)) => return None,
        }
    }
    let mut left = u.tail_bits;
    for &b in &u.tail {
        let n = left.min(8);
        w.put(u64::from(b), n);
        left -= n;
    }
    Some(w.out)
}

#[derive(Clone, Copy)]
enum Col {
    Jump = 1,
    KeyMode,
    KeyPos,
    KeySize,
    Key,
    ValueMode,
    Value,
    Fixed,
    Fields,
    Same,
}

fn col(t: Path, kind: Kind, c: Col) -> ColumnKey {
    keys::key(kind, TOP, t.field(c as u32))
}

fn int(t: Path, c: Col) -> ColumnKey {
    col(t, Kind::StringTable, c)
}

const KEY_NONE: u64 = 0;
const KEY_PLAIN: u64 = 1;
const KEY_PREFIX_FROM_HISTORY: u64 = 2;

const VALUE_NONE: u64 = 0;
const VALUE_BYTES: u64 = 1;
const VALUE_COMPRESSED: u64 = 2;
const VALUE_FIXED: u64 = 3;
const VALUE_MODIFIER: u64 = 4;

const FIELD_CHANGED: u64 = 0;
const FIELD_SAME_AS_LAST_VALUE: u64 = 1;
const END_OF_FIELD_FLAGS: u64 = 2;

fn outer(c: u32) -> ColumnKey {
    keys::key(
        Kind::StringTable,
        TOP,
        Path::ROOT.field(0x4300_0001).field(c),
    )
}
const OUTER_TAGS: u32 = 0;
const OUTER_TABLE: u32 = 1;
const OUTER_COUNT: u32 = 2;
const OUTER_TAIL_BITS: u32 = 3;

fn tail_key() -> ColumnKey {
    keys::key(Kind::Tail, TOP, Path::ROOT.field(0x4300_0001))
}

const TAG_TABLE: u64 = 1 << 3;
const TAG_COUNT: u64 = 2 << 3;
const TAG_DATA: u64 = (3 << 3) | 2;

struct Outer<'a> {
    tags: Vec<u64>,
    table_id: Option<u64>,
    count: Option<u64>,
    data: Option<&'a [u8]>,
}

fn read_outer(payload: &[u8]) -> Option<Outer<'_>> {
    let mut o = Outer {
        tags: Vec::new(),
        table_id: None,
        count: None,
        data: None,
    };
    for f in wire::read_message(payload).ok()? {
        let (tag, first_of_its_field) = match (f.number, f.value) {
            (1, Value::Varint(v)) => (TAG_TABLE, o.table_id.replace(v).is_none()),
            (2, Value::Varint(v)) => (TAG_COUNT, o.count.replace(v).is_none()),
            (3, Value::Len(s)) => (TAG_DATA, o.data.replace(s).is_none()),
            _ => return None,
        };
        if !first_of_its_field {
            return None;
        }
        o.tags.push(tag);
    }
    Some(o)
}

fn bytes_of_each_field(b: &[u8]) -> Option<Vec<&[u8]>> {
    let mut pos = 0;
    let mut out = Vec::new();
    while pos < b.len() {
        let start = pos;
        wire::read_field(b, &mut pos).ok()?;
        out.push(&b[start..pos]);
    }
    Some(out)
}

fn flags_and_changed_fields(fields: &[&[u8]], last: Option<&Vec<u8>>) -> (Vec<u64>, Vec<u8>) {
    let last = last
        .and_then(|l| bytes_of_each_field(l))
        .unwrap_or_default();
    let flags: Vec<u64> = fields
        .iter()
        .enumerate()
        .map(|(i, f)| match last.get(i) == Some(f) {
            true => FIELD_SAME_AS_LAST_VALUE,
            false => FIELD_CHANGED,
        })
        .collect();
    let changed = fields
        .iter()
        .zip(&flags)
        .filter(|&(_, &flag)| flag == FIELD_CHANGED)
        .flat_map(|(f, _)| f.iter().copied())
        .collect();
    (flags, changed)
}

impl<E: EntityCodec> MessageCodec<E> {
    pub(super) fn split_string_update(
        &mut self,
        payload: &[u8],
        out: &mut dyn ColumnWriter,
    ) -> Result<bool, SplitError> {
        let Some(o) = read_outer(payload) else {
            return Ok(false);
        };
        let Some(id) = o.table_id.and_then(|i| usize::try_from(i).ok()) else {
            return Ok(false);
        };
        let Some(mut table) = self.string_tables.0.get_mut(id).and_then(Option::take) else {
            return Ok(false);
        };
        let data = o.data.unwrap_or_default();
        let update = parse(data, o.count.unwrap_or(0), &table)
            .filter(|u| write(u, &table).as_deref() == Some(data));
        let result = match update {
            Some(u) => self.emit_update(&o, &u, &mut table, out).map(|()| true),
            None => Ok(false),
        };
        self.string_tables.0[id] = Some(table);
        result
    }

    fn emit_update(
        &mut self,
        o: &Outer<'_>,
        u: &Update,
        t: &mut Table,
        out: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError> {
        out.push_int(keys::key(Kind::Form, TOP, Path::ROOT), MODELLED_FORM)?;
        for tag in &o.tags {
            out.push_int(outer(OUTER_TAGS), *tag)?;
        }
        out.push_int(outer(OUTER_TAGS), END_OF_MESSAGE_TAG)?;
        if let Some(v) = o.table_id {
            out.push_int(outer(OUTER_TABLE), v)?;
        }
        if let Some(v) = o.count {
            out.push_int(outer(OUTER_COUNT), v)?;
        }
        out.push_int(outer(OUTER_TAIL_BITS), u.tail_bits as u64)?;
        out.push_bytes(tail_key(), &u.tail)?;
        let p = t.columns_path;
        let mut index: i64 = -1;
        for e in &u.entries {
            index = next_index(index, e.jump);
            out.push_int(int(p, Col::Jump), e.jump.map_or(0, |v| u64::from(v) + 1))?;
            match &e.key {
                Key::None => out.push_int(int(p, Col::KeyMode), KEY_NONE)?,
                Key::Plain(s) => {
                    out.push_int(int(p, Col::KeyMode), KEY_PLAIN)?;
                    push_bytes(out, p, Col::Key, s)?;
                }
                Key::PrefixFromHistory {
                    places_back,
                    prefix_len,
                    suffix,
                } => {
                    out.push_int(int(p, Col::KeyMode), KEY_PREFIX_FROM_HISTORY)?;
                    out.push_int(int(p, Col::KeyPos), u64::from(*places_back))?;
                    out.push_int(int(p, Col::KeySize), u64::from(*prefix_len))?;
                    push_bytes(out, p, Col::Key, suffix)?;
                }
            }
            match &e.val {
                Val::None => out.push_int(int(p, Col::ValueMode), VALUE_NONE)?,
                Val::Fixed(v) => {
                    out.push_int(int(p, Col::ValueMode), VALUE_FIXED)?;
                    out.push_int(int(p, Col::Fixed), u64::from(*v))?;
                }
                Val::Bytes { compressed, data } => {
                    let modifier = match (
                        t.holds_modifier_entries && !compressed,
                        bytes_of_each_field(data),
                    ) {
                        (true, Some(fields)) => Some(flags_and_changed_fields(
                            &fields,
                            t.last_value_at_index.get(&index),
                        )),
                        _ => None,
                    };
                    let tree = match &modifier {
                        Some((_, changed)) => self
                            .tree(
                                changed,
                                schema_id(MODIFIER_ENTRY),
                                Scope::Message(UPDATE),
                                0,
                            )
                            .ok(),
                        None => None,
                    };
                    match (&modifier, tree) {
                        (Some((flags, _)), Some(tree)) => {
                            out.push_int(int(p, Col::ValueMode), VALUE_MODIFIER)?;
                            for f in flags {
                                out.push_int(int(p, Col::Same), *f)?;
                            }
                            out.push_int(int(p, Col::Same), END_OF_FIELD_FLAGS)?;
                            self.emit(&tree, TOP, p.field(Col::Fields as u32), false, out)?;
                        }
                        _ => {
                            let mode = if *compressed {
                                VALUE_COMPRESSED
                            } else {
                                VALUE_BYTES
                            };
                            out.push_int(int(p, Col::ValueMode), mode)?;
                            push_bytes(out, p, Col::Value, data)?;
                        }
                    }
                    t.last_value_at_index.insert(index, data.clone());
                }
            }
        }
        Ok(())
    }

    pub(super) fn join_string_update(
        &mut self,
        cols: &mut ColumnReader<'_>,
    ) -> Result<Vec<u8>, JoinError> {
        let mut tags = Vec::new();
        loop {
            match cols.int(outer(OUTER_TAGS))? {
                END_OF_MESSAGE_TAG => break,
                t => tags.push(t),
            }
        }
        let table_id = match tags.contains(&TAG_TABLE) {
            true => Some(cols.int(outer(OUTER_TABLE))?),
            false => None,
        };
        let count = match tags.contains(&TAG_COUNT) {
            true => Some(cols.int(outer(OUTER_COUNT))?),
            false => None,
        };
        let tail_bits = usize::try_from(cols.int(outer(OUTER_TAIL_BITS))?)
            .map_err(|_| bad("string table tail"))?;
        let tail = cols.bytes(tail_key(), tail_bits.div_ceil(8))?.to_vec();
        let id = table_id
            .and_then(|i| usize::try_from(i).ok())
            .ok_or(bad("string table id"))?;
        let mut table = self
            .string_tables
            .0
            .get_mut(id)
            .and_then(Option::take)
            .ok_or(bad("unknown string table"))?;
        let data = self
            .join_entries(cols, &mut table, count.unwrap_or(0))
            .and_then(|entries| {
                let u = Update {
                    entries,
                    tail_bits,
                    tail,
                };
                write(&u, &table).ok_or(bad("string table entry"))
            });
        self.string_tables.0[id] = Some(table);
        let data = data?;
        let mut out = Vec::new();
        for t in tags {
            let value = match t {
                TAG_TABLE => table_id.map(Value::Varint),
                TAG_COUNT => count.map(Value::Varint),
                TAG_DATA => Some(Value::Len(&data)),
                _ => None,
            }
            .ok_or(bad("string table tag"))?;
            let number = (t >> 3) as u32;
            wire::put_field(&mut out, &Field { number, value });
        }
        Ok(out)
    }

    fn join_entries(
        &mut self,
        cols: &mut ColumnReader<'_>,
        t: &mut Table,
        count: u64,
    ) -> Result<Vec<Entry>, JoinError> {
        let p = t.columns_path;
        let mut index: i64 = -1;
        let mut entries = Vec::new();
        for _ in 0..count {
            let jump = match cols.int(int(p, Col::Jump))? {
                0 => None,
                v => Some(small(v - 1)?),
            };
            index = next_index(index, jump);
            let key = match cols.int(int(p, Col::KeyMode))? {
                KEY_NONE => Key::None,
                KEY_PLAIN => Key::Plain(read_bytes(cols, p, Col::Key)?),
                KEY_PREFIX_FROM_HISTORY => {
                    let places_back = small(cols.int(int(p, Col::KeyPos))?)?;
                    let prefix_len = small(cols.int(int(p, Col::KeySize))?)?;
                    Key::PrefixFromHistory {
                        places_back,
                        prefix_len,
                        suffix: read_bytes(cols, p, Col::Key)?,
                    }
                }
                _ => return Err(bad("string table key mode")),
            };
            let val = match cols.int(int(p, Col::ValueMode))? {
                VALUE_NONE => Val::None,
                VALUE_FIXED => Val::Fixed(small(cols.int(int(p, Col::Fixed))?)?),
                mode @ (VALUE_BYTES | VALUE_COMPRESSED) => {
                    let data = read_bytes(cols, p, Col::Value)?;
                    t.last_value_at_index.insert(index, data.clone());
                    Val::Bytes {
                        compressed: mode == VALUE_COMPRESSED,
                        data,
                    }
                }
                VALUE_MODIFIER => {
                    let data = self.join_modifier(cols, p, t.last_value_at_index.get(&index))?;
                    t.last_value_at_index.insert(index, data.clone());
                    Val::Bytes {
                        compressed: false,
                        data,
                    }
                }
                _ => return Err(bad("string table value mode")),
            };
            entries.push(Entry { jump, key, val });
        }
        Ok(entries)
    }

    fn join_modifier(
        &mut self,
        cols: &mut ColumnReader<'_>,
        p: Path,
        last: Option<&Vec<u8>>,
    ) -> Result<Vec<u8>, JoinError> {
        let mut flags = Vec::new();
        loop {
            match cols.int(int(p, Col::Same))? {
                END_OF_FIELD_FLAGS => break,
                f => flags.push(f),
            }
        }
        let changed = self.join_fields(
            cols,
            TOP,
            p.field(Col::Fields as u32),
            schema_id(MODIFIER_ENTRY),
            0,
        )?;
        let last = last
            .and_then(|l| bytes_of_each_field(l))
            .unwrap_or_default();
        let mut changed = changed.into_iter();
        let mut data = Vec::new();
        for (i, flag) in flags.into_iter().enumerate() {
            match flag {
                FIELD_SAME_AS_LAST_VALUE => {
                    data.extend_from_slice(last.get(i).ok_or(bad("no earlier modifier field"))?)
                }
                FIELD_CHANGED => {
                    let field = changed.next().ok_or(bad("too few modifier fields"))?;
                    data.extend(encode(&[field])?);
                }
                _ => return Err(bad("modifier flag")),
            }
        }
        match changed.next() {
            Some(_) => Err(bad("too many modifier fields")),
            None => Ok(data),
        }
    }
}

fn bad(what: &'static str) -> JoinError {
    JoinError::invalid(Layer::Message, what)
}

fn small(v: u64) -> Result<u32, JoinError> {
    u32::try_from(v).map_err(|_| bad("string table value out of range"))
}

fn push_bytes(out: &mut dyn ColumnWriter, p: Path, c: Col, b: &[u8]) -> Result<(), SplitError> {
    out.push_int(col(p, Kind::Len, c), b.len() as u64)?;
    out.push_bytes(col(p, Kind::Bytes, c), b)
}

fn read_bytes(cols: &mut ColumnReader<'_>, p: Path, c: Col) -> Result<Vec<u8>, JoinError> {
    let n = usize::try_from(cols.int(col(p, Kind::Len, c))?).map_err(|_| bad("length"))?;
    Ok(cols.bytes(col(p, Kind::Bytes, c), n)?.to_vec())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{field, packet_frame, round_trip};
    use super::*;

    fn create(name: &str, fixed_bits: Option<u64>, flags: u64, varint: bool) -> (u32, Vec<u8>) {
        let mut m = Vec::new();
        field(&mut m, 1, Value::Len(name.as_bytes()));
        if let Some(bits) = fixed_bits {
            field(&mut m, 3, Value::Varint(1));
            field(&mut m, 5, Value::Varint(bits));
        }
        field(&mut m, 6, Value::Varint(flags));
        field(&mut m, 10, Value::Varint(u64::from(varint)));
        (CREATE, m)
    }

    fn update(id: u64, table: &Table, entries: Vec<Entry>) -> (u32, Vec<u8>) {
        let count = entries.len() as u64;
        let u = Update {
            entries,
            tail_bits: 0,
            tail: Vec::new(),
        };
        let data = write(&u, table).unwrap_or_default();
        let mut m = Vec::new();
        field(&mut m, 1, Value::Varint(id));
        field(&mut m, 2, Value::Varint(count));
        field(&mut m, 3, Value::Len(&data));
        (UPDATE, m)
    }

    fn modifier(serial: u64, stacks: u64, time: f32) -> Vec<u8> {
        let mut m = Vec::new();
        field(&mut m, 1, Value::Varint(1));
        field(&mut m, 3, Value::Varint(serial));
        field(&mut m, 5, Value::Varint(stacks));
        field(&mut m, 7, Value::Fixed32(time.to_bits()));
        m
    }

    fn bytes(data: Vec<u8>) -> Val {
        Val::Bytes {
            compressed: false,
            data,
        }
    }

    #[test]
    fn updates_rebuild_exactly_and_use_the_model() {
        let tables = [
            create("ActiveModifiers", None, 0, false),
            create("lightstyles", Some(3), 0, false),
            create("userinfo", None, 1, true),
        ];
        let (_, a) = &tables[0];
        let (_, f) = &tables[1];
        let (_, v) = &tables[2];
        let (a, f, v) = (
            table_of(a).unwrap(),
            table_of(f).unwrap(),
            table_of(v).unwrap(),
        );
        let key = |s: &str| Key::Plain(s.as_bytes().to_vec());
        let unknown_table = update(7, &a, vec![]);
        let count_that_does_not_match_the_data = {
            let (t, mut m) = update(0, &a, vec![]);
            m[3] = 5;
            (t, m)
        };
        let messages = vec![
            tables[0].clone(),
            tables[1].clone(),
            tables[2].clone(),
            update(
                0,
                &a,
                vec![
                    Entry {
                        jump: None,
                        key: key("m0"),
                        val: bytes(modifier(9, 1, 1.5)),
                    },
                    Entry {
                        jump: Some(40),
                        key: Key::None,
                        val: bytes(modifier(10, 1, 2.0)),
                    },
                ],
            ),
            update(
                0,
                &a,
                vec![
                    Entry {
                        jump: None,
                        key: Key::None,
                        val: bytes(modifier(9, 2, 1.5)),
                    },
                    Entry {
                        jump: Some(40),
                        key: Key::None,
                        val: bytes(vec![0xff]),
                    },
                    Entry {
                        jump: None,
                        key: Key::None,
                        val: Val::None,
                    },
                ],
            ),
            update(
                1,
                &f,
                vec![Entry {
                    jump: Some(3),
                    key: Key::PrefixFromHistory {
                        places_back: 2,
                        prefix_len: 7,
                        suffix: b"x".to_vec(),
                    },
                    val: Val::Fixed(5),
                }],
            ),
            update(
                2,
                &v,
                vec![Entry {
                    jump: None,
                    key: key("player"),
                    val: Val::Bytes {
                        compressed: true,
                        data: vec![1, 2, 3],
                    },
                }],
            ),
            unknown_table,
            count_that_does_not_match_the_data,
        ];
        let (cols, report) = round_trip(&[(7, packet_frame(messages, 0, &[]))]);
        assert!(report.fallbacks.is_empty(), "{report:?}");
        let forms = cols.0.get(&keys::key(Kind::Form, TOP, Path::ROOT));
        let generic = SPLIT_FORM;
        assert_eq!(
            forms,
            Some(&crate::columns::Column::Ints(vec![
                MODELLED_FORM,
                MODELLED_FORM,
                MODELLED_FORM,
                MODELLED_FORM,
                generic,
                generic,
            ]))
        );
        let modes = cols.0.get(&int(a.columns_path, Col::ValueMode));
        assert_eq!(
            modes,
            Some(&crate::columns::Column::Ints(vec![
                VALUE_MODIFIER,
                VALUE_MODIFIER,
                VALUE_MODIFIER,
                VALUE_BYTES,
                VALUE_NONE,
            ]))
        );
    }
}

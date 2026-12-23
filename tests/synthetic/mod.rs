use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use pbdems2::entity::field_path::FieldPath;
use pbdems2::entity::{Decoder, Serializer, SerializerContainer, SerializerField};
use remcoder::adapter::{DECODE_PROFILE, decode_send_tables};
use remcoder::container::{self, Command};
use remcoder::messages::bits as packet_bits;

pub const SEND_TABLES: u32 = 4;
pub const CLASS_INFO: u32 = 5;
pub const PACKET: u32 = 7;
pub const PACKET_ENTITIES: u32 = 55;

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    pub fn chance(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn pb_uint(out: &mut Vec<u8>, field: u32, v: u64) {
    pb_varint(out, u64::from(field) << 3);
    pb_varint(out, v);
}

fn pb_bytes(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    pb_varint(out, u64::from(field) << 3 | 2);
    pb_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn pb_f32(out: &mut Vec<u8>, field: u32, v: f32) {
    pb_varint(out, u64::from(field) << 3 | 5);
    out.extend_from_slice(&v.to_le_bytes());
}

#[derive(Clone, Debug, Default)]
pub struct FieldDef {
    pub ty: String,
    pub name: String,
    pub bits: Option<i32>,
    pub low: Option<f32>,
    pub high: Option<f32>,
    pub flags: Option<i32>,
    pub encoder: Option<String>,
    pub nested: Option<String>,
    pub poly: bool,
}

impl FieldDef {
    pub fn new(ty: &str, name: &str) -> Self {
        Self {
            ty: ty.into(),
            name: name.into(),
            ..Self::default()
        }
    }

    pub fn bits(self, bits: i32) -> Self {
        Self {
            bits: Some(bits),
            ..self
        }
    }

    pub fn range(self, low: f32, high: f32) -> Self {
        Self {
            low: Some(low),
            high: Some(high),
            ..self
        }
    }

    pub fn flags(self, flags: i32) -> Self {
        Self {
            flags: Some(flags),
            ..self
        }
    }

    pub fn encoder(self, encoder: &str) -> Self {
        Self {
            encoder: Some(encoder.into()),
            ..self
        }
    }

    pub fn nested(self, serializer: &str) -> Self {
        Self {
            nested: Some(serializer.into()),
            ..self
        }
    }

    pub fn poly(self) -> Self {
        Self { poly: true, ..self }
    }
}

#[derive(Clone, Debug)]
pub struct SerializerDef {
    pub name: String,
    pub fields: Vec<FieldDef>,
}

#[derive(Clone, Debug)]
pub struct SchemaDef {
    pub serializers: Vec<SerializerDef>,
    pub classes: Vec<(i32, String)>,
}

impl SchemaDef {
    pub fn send_tables(&self) -> Vec<u8> {
        let mut symbols: Vec<String> = Vec::new();
        let mut sym = |s: &str| -> u64 {
            match symbols.iter().position(|x| x == s) {
                Some(i) => i as u64,
                None => {
                    symbols.push(s.to_string());
                    symbols.len() as u64 - 1
                }
            }
        };
        let mut fields = Vec::new();
        let mut serializers = Vec::new();
        for serializer in &self.serializers {
            let mut indices = Vec::new();
            for f in &serializer.fields {
                let mut m = Vec::new();
                pb_uint(&mut m, 1, sym(&f.ty));
                pb_uint(&mut m, 2, sym(&f.name));
                if let Some(bits) = f.bits {
                    pb_uint(&mut m, 3, bits as u64);
                }
                if let Some(low) = f.low {
                    pb_f32(&mut m, 4, low);
                }
                if let Some(high) = f.high {
                    pb_f32(&mut m, 5, high);
                }
                if let Some(flags) = f.flags {
                    pb_uint(&mut m, 6, flags as u64);
                }
                if let Some(nested) = &f.nested {
                    pb_uint(&mut m, 7, sym(nested));
                }
                if let Some(encoder) = &f.encoder {
                    pb_uint(&mut m, 10, sym(encoder));
                }
                if f.poly {
                    pb_uint(&mut m, 11, 1);
                }
                pb_varint(&mut indices, fields.len() as u64);
                fields.push(m);
            }
            let mut s = Vec::new();
            pb_uint(&mut s, 1, sym(&serializer.name));
            pb_uint(&mut s, 2, 0);
            pb_bytes(&mut s, 3, &indices);
            serializers.push(s);
        }
        let mut flattened = Vec::new();
        for s in &serializers {
            pb_bytes(&mut flattened, 1, s);
        }
        for s in &symbols {
            pb_bytes(&mut flattened, 2, s.as_bytes());
        }
        for f in &fields {
            pb_bytes(&mut flattened, 3, f);
        }
        let mut data = Vec::new();
        pb_varint(&mut data, flattened.len() as u64);
        data.extend_from_slice(&flattened);
        let mut body = Vec::new();
        pb_bytes(&mut body, 1, &data);
        body
    }

    pub fn class_info(&self) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, name) in &self.classes {
            let mut c = Vec::new();
            pb_uint(&mut c, 1, *id as u64);
            pb_bytes(&mut c, 2, name.as_bytes());
            pb_bytes(&mut c, 3, name.as_bytes());
            pb_bytes(&mut body, 1, &c);
        }
        body
    }

    pub fn parsed(&self) -> SerializerContainer {
        let flattened = decode_send_tables(&self.send_tables()).expect("send tables decode");
        SerializerContainer::parse(flattened, DECODE_PROFILE).expect("send tables parse")
    }

    pub fn class_bits(&self) -> u32 {
        let max = self.classes.iter().map(|&(id, _)| id).max().unwrap_or(0) as u32;
        match max {
            0 => 1,
            m => 32 - m.leading_zeros(),
        }
    }

    pub fn class_name(&self, id: i32) -> &str {
        &self
            .classes
            .iter()
            .find(|&&(i, _)| i == id)
            .expect("class")
            .1
    }
}

#[derive(Default)]
pub struct Bits {
    pub bytes: Vec<u8>,
    pub len: usize,
}

const UBITVAR_EXTRA: [u32; 4] = [0, 4, 8, 28];
const UBITVARFP_PAYLOAD: [u32; 5] = [2, 4, 10, 17, 31];

impl Bits {
    pub fn put(&mut self, v: u64, n: u32) {
        for i in 0..n {
            if self.len.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if (v >> i) & 1 == 1 {
                let at = self.len % 8;
                if let Some(last) = self.bytes.last_mut() {
                    *last |= 1 << at;
                }
            }
            self.len += 1;
        }
    }

    pub fn ubitvar(&mut self, v: u32) {
        let selector = match v {
            0..16 => 0,
            16..256 => 1,
            256..4096 => 2,
            _ => 3,
        };
        match selector {
            0 => self.put(u64::from(v), 6),
            s => {
                self.put(u64::from(v & 15 | s << 4), 6);
                self.put(u64::from(v >> 4), UBITVAR_EXTRA[s as usize]);
            }
        }
    }

    pub fn ubitvarfp(&mut self, v: u32) {
        let selector = UBITVARFP_PAYLOAD
            .iter()
            .position(|&bits| u64::from(v) < 1u64 << bits)
            .expect("ubitvarfp value below 2^31");
        for _ in 0..selector {
            self.put(0, 1);
        }
        if selector < 4 {
            self.put(1, 1);
        }
        self.put(u64::from(v), UBITVARFP_PAYLOAD[selector]);
    }

    pub fn uvarint(&mut self, mut v: u64) {
        loop {
            let low = v & 0x7f;
            v >>= 7;
            if v == 0 {
                self.put(low, 8);
                return;
            }
            self.put(low | 0x80, 8);
        }
    }

    pub fn varint32_signed(&mut self, d: i32) {
        self.uvarint(u64::from(((d << 1) ^ (d >> 31)) as u32));
    }

    pub fn op(&mut self, op: usize) {
        let (code, len) = op_codes()[op];
        self.put(code, len);
    }
}

const HUFFMAN_WEIGHTS_BY_OP: [usize; 40] = [
    36271, 10334, 1375, 646, 4128, 35, 3, 521, 2942, 560, 471, 10530, 251, 1, 1, 1, 1, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 310, 2, 1, 1837, 149, 300, 634, 1, 1, 1, 76, 271, 99, 25474,
];

pub const FINISH: usize = 39;

enum Tree {
    Leaf(usize),
    Branch(Box<Tree>, Box<Tree>),
}

fn op_codes() -> [(u64, u32); 40] {
    let mut heap: BinaryHeap<(Reverse<usize>, usize, usize)> = HUFFMAN_WEIGHTS_BY_OP
        .iter()
        .enumerate()
        .map(|(op, &w)| (Reverse(w), op, op))
        .collect();
    let mut nodes: Vec<Option<Tree>> = (0..40).map(|op| Some(Tree::Leaf(op))).collect();
    let mut num = 40;
    while heap.len() > 1 {
        let (Some((Reverse(wl), _, l)), Some((Reverse(wr), _, r))) = (heap.pop(), heap.pop())
        else {
            break;
        };
        let left = nodes[l].take().expect("node");
        let right = nodes[r].take().expect("node");
        nodes.push(Some(Tree::Branch(Box::new(left), Box::new(right))));
        heap.push((Reverse(wl + wr), num, nodes.len() - 1));
        num += 1;
    }
    let root = heap
        .pop()
        .and_then(|(_, _, at)| nodes[at].take())
        .expect("root");
    let mut codes = [(0, 0); 40];
    let mut stack = vec![(&root, 0u64, 0u32)];
    while let Some((node, code, len)) = stack.pop() {
        match node {
            Tree::Leaf(op) => codes[*op] = (code, len),
            Tree::Branch(zero, one) => {
                stack.push((zero, code, len + 1));
                stack.push((one, code | 1 << len, len + 1));
            }
        }
    }
    codes
}

pub fn write_paths(bits: &mut Bits, paths: &[Vec<i32>], rng: &mut Rng) {
    let mut cur: Vec<i32> = vec![-1];
    for t in paths {
        let same_parent = t.len() == cur.len() && t[..t.len() - 1] == cur[..cur.len() - 1];
        let step = i64::from(*t.last().expect("path")) - i64::from(*cur.last().expect("path"));
        let pushes_one = t.len() == cur.len() + 1 && t[..cur.len()] == cur[..];
        let simple = rng.below(3) != 0;
        if simple && same_parent && (1..=4).contains(&step) {
            bits.op(step as usize - 1);
        } else if simple && same_parent && step >= 5 {
            bits.op(4);
            bits.ubitvarfp((step - 5) as u32);
        } else if simple && pushes_one && t[cur.len()] == 0 {
            bits.op(5);
        } else if simple && pushes_one {
            bits.op(6);
            bits.ubitvarfp(t[cur.len()] as u32);
        } else if t.len() < cur.len() {
            bits.op(35);
            bits.ubitvarfp((cur.len() - t.len()) as u32);
            for (i, &target) in t.iter().enumerate() {
                match target - cur[i] {
                    0 => bits.put(0, 1),
                    d => {
                        bits.put(1, 1);
                        bits.varint32_signed(d);
                    }
                }
            }
        } else {
            bits.op(26);
            for (i, &now) in cur.iter().enumerate() {
                match t[i] - now {
                    0 => bits.put(0, 1),
                    d => {
                        bits.put(1, 1);
                        bits.varint32_signed(d - 1);
                    }
                }
            }
            bits.ubitvar((t.len() - cur.len()) as u32);
            for &pushed in &t[cur.len()..] {
                bits.ubitvarfp(pushed as u32);
            }
        }
        cur = t.clone();
    }
    bits.op(FINISH);
}

pub fn field_at<'a>(serializer: &'a Serializer, path: &[i32]) -> Option<&'a SerializerField> {
    let mut field = serializer
        .fields
        .get(usize::try_from(path[0]).ok()?)?
        .as_ref();
    for &i in &path[1..] {
        let next = match (field.is_dynamic_array(), field.field_serializer.as_ref()) {
            (true, Some(fs)) => fs.fields.first(),
            (false, Some(fs)) => fs.fields.get(usize::try_from(i).ok()?),
            (_, None) => break,
        };
        field = next?.as_ref();
    }
    Some(field)
}

pub fn packed(path: &[i32]) -> Option<u64> {
    let mut fp = FieldPath::default();
    for (i, &c) in path.iter().enumerate() {
        fp.data[i] = i16::try_from(c).ok()?;
    }
    fp.last = path.len() - 1;
    fp.try_pack()
}

pub fn path_is_named(serializer: &Serializer, path: &[i32]) -> bool {
    path.len() <= 7
        && packed(path).is_some_and(|key| serializer.field_name_for_key(key).is_some())
        && field_at(serializer, path).is_some()
}

pub fn paths_of(serializer: &Serializer, depth: usize, elements: i32) -> Vec<Vec<i32>> {
    let mut out = Vec::new();
    let mut stack: Vec<Vec<i32>> = (0..serializer.fields.len() as i32)
        .rev()
        .map(|i| vec![i])
        .collect();
    while let Some(path) = stack.pop() {
        if !path_is_named(serializer, &path) {
            continue;
        }
        out.push(path.clone());
        let Some(field) = field_at(serializer, &path) else {
            continue;
        };
        let children = match (&field.field_serializer, field.is_dynamic_array()) {
            (Some(_), true) => elements,
            (Some(fs), false) => (fs.fields.len() as i32).min(elements.max(8)),
            (None, _) => 0,
        };
        if path.len() < depth {
            for k in (0..children).rev() {
                let mut child = path.clone();
                child.push(k);
                stack.push(child);
            }
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Values {
    Random,
    Extreme,
    Wide,
    Text(u64),
}

const EXTREME_U64: [u64; 9] = [
    0,
    1,
    0x7f,
    0x80,
    u32::MAX as u64,
    1 << 63,
    (1 << 63) - 1,
    u64::MAX - 1,
    u64::MAX,
];

const EXTREME_F32_BITS: [u64; 10] = [
    0,
    0x8000_0000,
    0x7f80_0000,
    0xff80_0000,
    0x7fc0_0000,
    0x7f80_0001,
    0x7fff_ffff,
    0xffff_ffff,
    0x0000_0001,
    0x7f7f_ffff,
];

fn some_bits(rng: &mut Rng, n: u32, values: Values) -> u64 {
    let all = match n {
        0 => 0,
        64.. => u64::MAX,
        n => (1u64 << n) - 1,
    };
    match (values, rng.below(4)) {
        (Values::Wide, _) => all,
        (Values::Extreme, 0) => 0,
        (Values::Extreme, 1) => all,
        (Values::Extreme, 2) => 1u64.checked_shl(n.saturating_sub(1)).unwrap_or(0) & all,
        _ => rng.next() & all,
    }
}

fn some_u64(rng: &mut Rng, values: Values) -> u64 {
    match values {
        Values::Extreme => *rng.pick(&EXTREME_U64),
        Values::Wide => (1 << 40) + 300,
        Values::Random | Values::Text(_) => rng.next() >> rng.below(64),
    }
}

fn coord(bits: &mut Bits, rng: &mut Rng, values: Values) {
    let has_int = rng.chance(2) || values == Values::Extreme;
    let has_frac = rng.chance(2);
    bits.put(u64::from(has_int), 1);
    bits.put(u64::from(has_frac), 1);
    if has_int || has_frac {
        bits.put(rng.below(2), 1);
    }
    if has_int {
        bits.put(some_bits(rng, 14, values), 14);
    }
    if has_frac {
        bits.put(some_bits(rng, 5, values), 5);
    }
}

fn normal(bits: &mut Bits, rng: &mut Rng, values: Values) {
    bits.put(rng.below(2), 1);
    bits.put(some_bits(rng, 11, values), 11);
}

pub fn write_value(bits: &mut Bits, decoder: &Decoder, rng: &mut Rng, values: Values) {
    match decoder {
        Decoder::Bool => bits.put(rng.below(2), 1),
        Decoder::I64 | Decoder::U64 | Decoder::Default => bits.uvarint(some_u64(rng, values)),
        Decoder::I64Fixed8 | Decoder::U64Fixed8 => bits.put(some_bits(rng, 8, values), 8),
        Decoder::U64Fixed64 => bits.put(some_u64(rng, values), 64),
        Decoder::F32NoScale => {
            let v = match values {
                Values::Extreme => *rng.pick(&EXTREME_F32_BITS),
                Values::Wide => 0xdead_beef,
                Values::Random | Values::Text(_) => rng.next() & 0xffff_ffff,
            };
            bits.put(v, 32);
        }
        Decoder::F32SimulationTime | Decoder::Ammo => {
            bits.uvarint(some_bits(rng, 35, values));
        }
        Decoder::F32Coord => coord(bits, rng, values),
        Decoder::F32Normal => normal(bits, rng, values),
        Decoder::F32Quantized(qf) => {
            let flags = qf.flag_count();
            let stop_at = rng.below(u64::from(flags) + 2);
            for flag in 0..flags {
                if u64::from(flag) == stop_at {
                    bits.put(1, 1);
                    return;
                }
                bits.put(0, 1);
            }
            bits.put(some_bits(rng, qf.bit_count(), values), qf.bit_count());
        }
        Decoder::String => {
            let len = match values {
                Values::Extreme | Values::Wide => *rng.pick(&[0, 1, 255, 256]),
                Values::Text(len) => len,
                Values::Random => rng.below(12),
            };
            for _ in 0..len {
                bits.put(rng.below(255) + 1, 8);
            }
            bits.put(0, 8);
        }
        Decoder::BinaryBlock => {
            let len = match values {
                Values::Extreme | Values::Wide => *rng.pick(&[0, 1, 300]),
                Values::Random | Values::Text(_) => rng.below(12),
            };
            bits.uvarint(len);
            for _ in 0..len {
                bits.put(rng.below(256), 8);
            }
        }
        Decoder::Vector2(inner) => (0..2).for_each(|_| write_value(bits, inner, rng, values)),
        Decoder::Vector3(inner) => (0..3).for_each(|_| write_value(bits, inner, rng, values)),
        Decoder::Vector4(inner) => (0..4).for_each(|_| write_value(bits, inner, rng, values)),
        Decoder::FloatVecN { count, inner } => {
            (0..*count).for_each(|_| write_value(bits, inner, rng, values))
        }
        Decoder::Vector3Normal => {
            let has_x = rng.chance(2) || values == Values::Extreme;
            let has_y = rng.chance(2);
            bits.put(u64::from(has_x), 1);
            bits.put(u64::from(has_y), 1);
            if has_x {
                normal(bits, rng, values);
            }
            if has_y {
                normal(bits, rng, values);
            }
            bits.put(rng.below(2), 1);
        }
        Decoder::Poly => {
            bits.put(rng.below(2), 1);
            let v = match values {
                Values::Extreme | Values::Wide => *rng.pick(&[0, 15, 16, 4095, 4096, u32::MAX]),
                Values::Random | Values::Text(_) => rng.below(300) as u32,
            };
            bits.ubitvar(v);
        }
        Decoder::QAnglePrecise | Decoder::QAnglePreciseRaw => {
            let present: Vec<bool> = (0..3)
                .map(|_| rng.chance(2) || values == Values::Extreme)
                .collect();
            present.iter().for_each(|&p| bits.put(u64::from(p), 1));
            for &p in &present {
                if p {
                    bits.put(some_bits(rng, 20, values), 20);
                }
            }
        }
        Decoder::QAnglePitchYaw { bit_count } => (0..2)
            .for_each(|_| bits.put(some_bits(rng, *bit_count as u32, values), *bit_count as u32)),
        Decoder::QAngleBitCount { bit_count } => (0..3)
            .for_each(|_| bits.put(some_bits(rng, *bit_count as u32, values), *bit_count as u32)),
        Decoder::QAngleCoord => {
            let present: Vec<bool> = (0..3).map(|_| rng.chance(2)).collect();
            present.iter().for_each(|&p| bits.put(u64::from(p), 1));
            for &p in &present {
                if p {
                    coord(bits, rng, values);
                }
            }
        }
        other => panic!("no writer for {other:?}"),
    }
}

pub enum Update {
    Create {
        slot: u32,
        class: i32,
        serial: u64,
        paths: Vec<Vec<i32>>,
    },
    Delta {
        slot: u32,
        paths: Vec<Vec<i32>>,
    },
    Hidden {
        slot: u32,
    },
    Delete {
        slot: u32,
    },
    Leave {
        slot: u32,
    },
}

impl Update {
    fn slot(&self) -> u32 {
        match self {
            Update::Create { slot, .. }
            | Update::Delta { slot, .. }
            | Update::Hidden { slot }
            | Update::Delete { slot }
            | Update::Leave { slot } => *slot,
        }
    }
}

pub struct Message {
    pub updates: Vec<Update>,
    pub is_delta: bool,
    pub pvs_bits: bool,
    pub values: Values,
    pub trailer: Vec<(u64, u32)>,
    pub serialized: Serialized,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Serialized {
    Absent,
    Derived,
    Arbitrary,
}

pub struct World {
    pub schema: SchemaDef,
    pub serializers: SerializerContainer,
    pub live: BTreeMap<u32, i32>,
}

impl World {
    pub fn new(schema: SchemaDef) -> Self {
        let serializers = schema.parsed();
        Self {
            schema,
            serializers,
            live: BTreeMap::new(),
        }
    }

    pub fn redefine(&mut self, schema: SchemaDef) {
        self.serializers = schema.parsed();
        self.schema = schema;
    }

    pub fn serializer_of(&self, class: i32) -> &Serializer {
        self.serializers
            .get(self.schema.class_name(class))
            .expect("serializer of class")
    }

    fn fields(
        &self,
        bits: &mut Bits,
        class: i32,
        paths: &[Vec<i32>],
        rng: &mut Rng,
        values: Values,
    ) -> u32 {
        let start = bits.len;
        write_paths(bits, paths, rng);
        let serializer = self.serializer_of(class);
        for path in paths {
            let field = field_at(serializer, path).expect("path resolves");
            write_value(bits, &field.metadata.decoder, rng, values);
        }
        (bits.len - start) as u32
    }

    pub fn entity_data(&mut self, message: &Message, rng: &mut Rng) -> (Vec<u8>, Vec<u32>) {
        let mut bits = Bits::default();
        let mut previous: i64 = -1;
        let mut lengths = Vec::new();
        for update in &message.updates {
            let slot = i64::from(update.slot());
            bits.ubitvar((slot - previous - 1) as u32);
            previous = slot;
            match update {
                Update::Create {
                    slot,
                    class,
                    serial,
                    paths,
                } => {
                    bits.put(2, 2);
                    bits.put(*class as u64, self.schema.class_bits());
                    bits.put(*serial, 17);
                    bits.uvarint(rng.below(1 << 20));
                    lengths.push(self.fields(&mut bits, *class, paths, rng, message.values));
                    self.live.insert(*slot, *class);
                }
                Update::Delta { slot, paths } => {
                    bits.put(0, 2);
                    if message.pvs_bits {
                        bits.put(rng.below(2) << 1, 2);
                    }
                    let class = *self.live.get(slot).expect("delta of a live entity");
                    lengths.push(self.fields(&mut bits, class, paths, rng, message.values));
                }
                Update::Hidden { .. } => {
                    bits.put(0, 2);
                    bits.put(1 | rng.below(2) << 1, 2);
                }
                Update::Delete { slot } => {
                    bits.put(3, 2);
                    self.live.remove(slot);
                }
                Update::Leave { .. } => bits.put(1, 2),
            }
        }
        for &(v, n) in &message.trailer {
            bits.put(v, n);
        }
        let pad = (8 - bits.len % 8) % 8;
        bits.put(rng.next(), pad as u32);
        (bits.bytes, lengths)
    }

    pub fn payload(&mut self, message: &Message, rng: &mut Rng) -> Vec<u8> {
        let (data, lengths) = self.entity_data(message, rng);
        packet_entities(message, &data, &lengths, rng)
    }
}

pub fn packet_entities(message: &Message, data: &[u8], lengths: &[u32], rng: &mut Rng) -> Vec<u8> {
    let mut out = Vec::new();
    pb_uint(&mut out, 1, 2048);
    pb_uint(&mut out, 2, message.updates.len() as u64);
    pb_uint(&mut out, 3, u64::from(message.is_delta));
    pb_bytes(&mut out, 7, data);
    match message.serialized {
        Serialized::Absent => {}
        Serialized::Derived => {
            let mut derived = Vec::new();
            lengths
                .iter()
                .for_each(|&l| pb_varint(&mut derived, u64::from(l)));
            pb_bytes(&mut out, 13, &derived);
        }
        Serialized::Arbitrary => {
            let junk: Vec<u8> = (0..rng.below(9)).map(|_| rng.next() as u8).collect();
            pb_bytes(&mut out, 13, &junk);
        }
    }
    if message.pvs_bits {
        pb_uint(&mut out, 16, 1);
    }
    out
}

pub fn raw_message_55(fields: &[(u32, &[u8])], message: &Message) -> Vec<u8> {
    let mut out = Vec::new();
    pb_uint(&mut out, 2, message.updates.len() as u64);
    pb_uint(&mut out, 3, u64::from(message.is_delta));
    for &(field, bytes) in fields {
        pb_bytes(&mut out, field, bytes);
    }
    if message.pvs_bits {
        pb_uint(&mut out, 16, 1);
    }
    out
}

pub fn packet_frame(messages: Vec<(u32, Vec<u8>)>) -> Vec<u8> {
    let mut body = Vec::new();
    pb_bytes(&mut body, 3, &packet_bits::write(messages, 0, &[]));
    body
}

#[derive(Default)]
pub struct Replay {
    pub frames: Vec<(u32, u32, Vec<u8>)>,
    tick: u32,
}

impl Replay {
    pub fn frame(&mut self, command: u32, body: Vec<u8>) {
        self.tick += 1;
        self.frames.push((command, self.tick, body));
    }

    pub fn schema(&mut self, schema: &SchemaDef) {
        self.frame(SEND_TABLES, schema.send_tables());
        self.frame(CLASS_INFO, schema.class_info());
    }

    pub fn entities(&mut self, payload: Vec<u8>) {
        self.frame(PACKET, packet_frame(vec![(PACKET_ENTITIES, payload)]));
    }

    pub fn bytes(&self) -> Vec<u8> {
        let mut file = container::MAGIC.to_vec();
        file.extend([0x4e, 0x16, 0xa2, 0x03, 0x49, 0x16, 0xa2, 0x03]);
        for (command, tick, body) in &self.frames {
            container::write_frame(&mut file, Command(*command), *tick, body);
        }
        file
    }
}

pub fn every_decoder_schema() -> SchemaDef {
    let leaf = SerializerDef {
        name: "CInventedLeaf".into(),
        fields: vec![
            FieldDef::new("uint16", "m_nLeafCount"),
            FieldDef::new("CInventedLeafInner", "m_inner").nested("CInventedLeafInner"),
        ],
    };
    let inner = SerializerDef {
        name: "CInventedLeafInner".into(),
        fields: vec![
            FieldDef::new("bool", "m_bInner"),
            FieldDef::new("CInventedDeep1", "m_deep").nested("CInventedDeep1"),
        ],
    };
    let mut deep: Vec<SerializerDef> = (1..=5)
        .rev()
        .map(|level| SerializerDef {
            name: format!("CInventedDeep{level}"),
            fields: match level {
                5 => vec![
                    FieldDef::new("int32", "m_nBottom"),
                    FieldDef::new("float32", "m_flBottom"),
                ],
                _ => vec![
                    FieldDef::new("uint8", "m_nLevel"),
                    FieldDef::new(&format!("CInventedDeep{}", level + 1), "m_next")
                        .nested(&format!("CInventedDeep{}", level + 1)),
                ],
            },
        })
        .collect();
    let thing = SerializerDef {
        name: "CInventedThing".into(),
        fields: vec![
            FieldDef::new("bool", "m_bLit"),
            FieldDef::new("int32", "m_nSigned"),
            FieldDef::new("uint64", "m_nUnsigned"),
            FieldDef::new("int16", "m_nSmallSigned").encoder("fixed8"),
            FieldDef::new("uint8", "m_nSmallUnsigned").encoder("fixed8"),
            FieldDef::new("uint64", "m_nWide").encoder("fixed64"),
            FieldDef::new("float32", "m_flPlain"),
            FieldDef::new("float32", "m_flSimulationTime"),
            FieldDef::new("float32", "m_flCoord").encoder("coord"),
            FieldDef::new("float32", "m_flNormal").encoder("normal"),
            FieldDef::new("float32", "m_flQuantized")
                .bits(10)
                .range(-100.0, 100.0),
            FieldDef::new("float32", "m_flQuantizedRounded")
                .bits(7)
                .range(0.0, 1.0)
                .flags(1),
            FieldDef::new("float32", "m_flQuantizedExact")
                .bits(12)
                .range(-8.0, 8.0)
                .flags(4),
            FieldDef::new("CUtlString", "m_szLabel"),
            FieldDef::new("char[32]", "m_szFixedLabel"),
            FieldDef::new("CUtlBinaryBlock", "m_blob"),
            FieldDef::new("Vector", "m_vecPlace"),
            FieldDef::new("Vector", "m_vecPlaceQuantized")
                .bits(16)
                .range(-4096.0, 4096.0),
            FieldDef::new("Vector", "m_vecFacing").encoder("normal"),
            FieldDef::new("Vector2D", "m_vecFlat").encoder("coord"),
            FieldDef::new("Vector4D", "m_vecFour"),
            FieldDef::new("Quaternion", "m_qTurn"),
            FieldDef::new("CTransform", "m_xform")
                .bits(18)
                .range(-1.0, 1.0),
            FieldDef::new("QAngle", "m_angPrecise").encoder("qangle_precise"),
            FieldDef::new("QAngle", "m_angPitchYaw")
                .bits(13)
                .encoder("qangle_pitch_yaw"),
            FieldDef::new("QAngle", "m_angBits").bits(9),
            FieldDef::new("QAngle", "m_angCoord"),
            FieldDef::new("CInventedPolymorph", "m_pChosen").poly(),
            FieldDef::new("CInventedThing*", "m_hOwner"),
            FieldDef::new("uint32[4]", "m_nFour"),
            FieldDef::new("CNetworkUtlVectorBase< int32 >", "m_vecGrowing"),
            FieldDef::new("CNetworkUtlVectorBase< CInventedLeaf >", "m_vecLeaves")
                .nested("CInventedLeaf"),
            FieldDef::new("CInventedLeaf[3]", "m_leafTrio").nested("CInventedLeaf"),
            FieldDef::new("CInventedLeaf", "m_oneLeaf").nested("CInventedLeaf"),
            FieldDef::new("QAngle", "m_angEyeAngles")
                .bits(11)
                .encoder("qangle_pitch_yaw"),
            FieldDef::new("QAngle", "m_angClientCamera")
                .bits(11)
                .encoder("qangle_pitch_yaw"),
        ],
    };
    let other = SerializerDef {
        name: "CInventedOther".into(),
        fields: vec![
            FieldDef::new("uint32", "m_nKind"),
            FieldDef::new("CUtlString", "m_szName"),
            FieldDef::new("float32", "m_flSize")
                .bits(8)
                .range(0.0, 64.0),
        ],
    };
    let mut serializers = Vec::new();
    serializers.append(&mut deep);
    serializers.push(inner);
    serializers.push(leaf);
    serializers.push(thing);
    serializers.push(other);
    SchemaDef {
        serializers,
        classes: vec![(1, "CInventedThing".into()), (6, "CInventedOther".into())],
    }
}

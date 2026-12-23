pub mod bits;
pub mod keys;
mod schema;
mod sound;
mod stringtable;
mod usercmd;
pub mod wire;

use std::collections::BTreeMap;

use crate::codec::FrameCodec;
use crate::columns::{ColumnKey, ColumnReader, ColumnWriter, JoinError, Layer, SplitError};
use crate::entity::{EntityCodec, Joined, ObserveError, PacketEntities};
use keys::{Kind, Path, Top};
use wire::{Field, Value, WireError};

const MESSAGE_FIELD_STORED_AS_BYTES: u64 = 1 << 40;
const END_OF_MESSAGE_TAG: u64 = 0;
const MAX_NESTING_DEPTH: usize = 16;

const SPLIT_FORM: u64 = 0;
const RAW_FORM: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Fallback {
    MessageStoredRaw(WireError),
    PacketStoredRaw(bits::PacketError),
    FieldAsBytes(WireError),
    EntityRefused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    Frame(u32),
    Message(u32),
    Packet,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub fallbacks: BTreeMap<(Scope, Fallback), (u64, u64)>,
}

impl Report {
    fn count(&mut self, scope: Scope, why: Fallback, bytes: usize) {
        let e = self.fallbacks.entry((scope, why)).or_default();
        e.0 += 1;
        e.1 += bytes as u64;
    }
}

enum Node<'a> {
    Scalar(Value<'a>),
    Bytes(&'a [u8]),
    BytesNotMessage(&'a [u8]),
    Message(Vec<(u32, Node<'a>)>),
    PacketData(&'a [u8]),
    EntityData(&'a [u8]),
    SoundParams(&'a [u8]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Special {
    PacketData,
    EntityData,
    SoundParams,
}

struct SpecialMessageSchemaIds {
    packet: Option<u16>,
    packet_entities: Option<u16>,
    sound_event: Option<u16>,
}

fn schema_id(name: &str) -> Option<u16> {
    schema::MESSAGE_NAMES
        .binary_search(&name)
        .ok()
        .and_then(|i| u16::try_from(i).ok())
}

fn lookup(table: &[(u32, u16)], key: u32) -> Option<u16> {
    table
        .binary_search_by_key(&key, |&(k, _)| k)
        .ok()
        .map(|i| table[i].1)
}

fn child(schema: Option<u16>, field: u32) -> Option<u16> {
    let s = schema?;
    schema::NESTED_MESSAGE_FIELDS
        .binary_search_by(|&(m, f, _)| (m, f).cmp(&(s, field)))
        .ok()
        .map(|i| schema::NESTED_MESSAGE_FIELDS[i].2)
}

const COMPRESSED_FLAG: u32 = 64;

pub(crate) const PACKET_ENTITIES: u32 = 55;
const NET_TICK_MESSAGE: u32 = 4;

const PACKET_DATA_FIELD: u32 = 3;
const UPDATED_ENTRIES_FIELD: u32 = 2;
const IS_DELTA_FIELD: u32 = 3;
const ENTITY_DATA_FIELD: u32 = 7;
const SERIALIZED_ENTITIES_FIELD: u32 = 13;
const HAS_PVS_VIS_BITS_FIELD: u32 = 16;
const PACKED_PARAMS_FIELD: u32 = 5;
const NET_TICK_TICK_FIELD: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntityForm {
    Handed = 0,
    Refused = 1,
    NotOffered = 2,
}

const ENTITY_HANDED: u64 = EntityForm::Handed as u64;
const ENTITY_REFUSED: u64 = EntityForm::Refused as u64;
const ENTITY_NOT_OFFERED: u64 = EntityForm::NotOffered as u64;

fn entity_form_key() -> ColumnKey {
    keys::key(
        Kind::Form,
        Top::Message(PACKET_ENTITIES),
        Path::ROOT.field(ENTITY_DATA_FIELD),
    )
}

fn net_tick_key() -> ColumnKey {
    keys::key(
        Kind::Varint,
        Top::Message(NET_TICK_MESSAGE),
        Path::ROOT.field(NET_TICK_TICK_FIELD),
    )
}

pub struct MessageCodec<E: EntityCodec> {
    entity: E,
    known: SpecialMessageSchemaIds,
    report: Report,
    first_observe_error: Option<ObserveError>,
    frame_tick: u32,
    entity_form_being_joined: Option<u64>,
    user_commands: usercmd::State,
    string_tables: stringtable::TablesInCreationOrder,
}

impl<E: EntityCodec> MessageCodec<E> {
    pub fn new(entity: E) -> Self {
        Self {
            entity,
            known: SpecialMessageSchemaIds {
                packet: schema_id("CDemoPacket"),
                packet_entities: schema_id("CSVCMsg_PacketEntities"),
                sound_event: schema_id("CMsgSosStartSoundEvent"),
            },
            report: Report::default(),
            first_observe_error: None,
            frame_tick: 0,
            entity_form_being_joined: None,
            user_commands: usercmd::State::default(),
            string_tables: stringtable::TablesInCreationOrder::default(),
        }
    }

    pub fn report(&self) -> &Report {
        &self.report
    }

    pub fn observe_error(&self) -> Option<&ObserveError> {
        self.first_observe_error.as_ref()
    }

    pub fn entity(&self) -> &E {
        &self.entity
    }

    fn special(&self, schema: Option<u16>, field: u32) -> Option<Special> {
        match (schema, field) {
            (Some(s), PACKET_DATA_FIELD) if Some(s) == self.known.packet => {
                Some(Special::PacketData)
            }
            (Some(s), ENTITY_DATA_FIELD | SERIALIZED_ENTITIES_FIELD)
                if Some(s) == self.known.packet_entities =>
            {
                Some(Special::EntityData)
            }
            (Some(s), PACKED_PARAMS_FIELD) if Some(s) == self.known.sound_event => {
                Some(Special::SoundParams)
            }
            _ => None,
        }
    }

    fn tree<'a>(
        &mut self,
        b: &'a [u8],
        schema: Option<u16>,
        scope: Scope,
        depth: usize,
    ) -> Result<Vec<(u32, Node<'a>)>, WireError> {
        let mut nodes = Vec::new();
        let mut pos = 0;
        while pos < b.len() {
            let Field { number, value } = wire::read_field(b, &mut pos)?;
            nodes.push((number, Node::Scalar(value)));
        }
        for (number, node) in &mut nodes {
            let Node::Scalar(Value::Len(s)) = *node else {
                continue;
            };
            *node = match (self.special(schema, *number), child(schema, *number)) {
                (Some(Special::PacketData), _) => Node::PacketData(s),
                (Some(Special::EntityData), _) => Node::EntityData(s),
                (Some(Special::SoundParams), _) => Node::SoundParams(s),
                (None, Some(c)) if depth < MAX_NESTING_DEPTH => {
                    match self.tree(s, Some(c), scope, depth + 1) {
                        Ok(t) => Node::Message(t),
                        Err(e) => {
                            self.report.count(scope, Fallback::FieldAsBytes(e), s.len());
                            Node::BytesNotMessage(s)
                        }
                    }
                }
                (None, _) => Node::Bytes(s),
            };
        }
        Ok(nodes)
    }

    fn emit(
        &mut self,
        tree: &[(u32, Node<'_>)],
        top: Top,
        path: Path,
        handed: bool,
        out: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError> {
        let tags = keys::key(Kind::Tag, top, path);
        for (number, node) in tree {
            let number = *number;
            let at = path.field(number);
            let tag = (u64::from(number) << 3)
                | match node {
                    Node::Scalar(v) => u64::from(v.wire_type()),
                    Node::BytesNotMessage(_) => 2 | MESSAGE_FIELD_STORED_AS_BYTES,
                    _ => 2,
                };
            out.push_int(tags, tag)?;
            match node {
                Node::Scalar(Value::Varint(v)) => {
                    let key = keys::key(Kind::Varint, top, at);
                    out.push_int(key, self.store_against_prediction(key, *v))?
                }
                Node::Scalar(Value::Fixed64(v)) => {
                    push_fixed64(out, keys::key(Kind::Fixed64, top, at), *v)?
                }
                Node::Scalar(Value::Fixed32(v)) => {
                    push_fixed32(out, keys::key(Kind::Fixed32, top, at), *v)?
                }
                Node::Scalar(Value::BareTag) => {}
                Node::Scalar(Value::Len(s)) | Node::Bytes(s) | Node::BytesNotMessage(s) => {
                    out.push_int(keys::key(Kind::Len, top, at), s.len() as u64)?;
                    out.push_bytes(keys::key(Kind::Bytes, top, at), s)?;
                }
                Node::Message(t) => self.emit(t, top, at, false, out)?,
                Node::PacketData(s) => self.split_packet(s, out)?,
                Node::SoundParams(s) => sound::split_packed_params(out, top, at, s)?,
                Node::EntityData(_) if handed => {}
                Node::EntityData(s) => {
                    out.push_int(keys::key(Kind::Len, top, at), s.len() as u64)?;
                    out.push_bytes(keys::key(Kind::Bytes, top, at), s)?;
                }
            }
        }
        out.push_int(tags, END_OF_MESSAGE_TAG)
    }

    fn split_entities(
        &mut self,
        tree: &[(u32, Node<'_>)],
        out: &mut dyn ColumnWriter,
    ) -> Result<EntityForm, SplitError> {
        let bytes_of_field = |field: u32| -> Vec<&[u8]> {
            tree.iter()
                .filter_map(|(n, node)| match node {
                    Node::EntityData(s) if *n == field => Some(*s),
                    _ => None,
                })
                .collect()
        };
        let data = bytes_of_field(ENTITY_DATA_FIELD);
        let serialized = bytes_of_field(SERIALIZED_ENTITIES_FIELD);
        let form = match (data.as_slice(), serialized.as_slice()) {
            ([data], serialized @ ([] | [_])) => {
                let fields = entity_fields_of_tree(tree);
                match self
                    .entity
                    .split(&fields, data, serialized.first().copied(), out)
                {
                    Ok(()) => EntityForm::Handed,
                    Err(e @ SplitError::KindMismatch { .. }) => return Err(e),
                    Err(SplitError::Unsupported { .. }) => {
                        self.report.count(
                            Scope::Message(PACKET_ENTITIES),
                            Fallback::EntityRefused,
                            data.len(),
                        );
                        EntityForm::Refused
                    }
                }
            }
            _ => EntityForm::NotOffered,
        };
        out.push_int(entity_form_key(), form as u64)?;
        Ok(form)
    }

    fn split_packet(&mut self, data: &[u8], out: &mut dyn ColumnWriter) -> Result<(), SplitError> {
        let top = Top::Packet;
        let root = Path::ROOT;
        match bits::parse(data) {
            Ok(p) => {
                out.push_int(keys::key(Kind::Form, top, root), SPLIT_FORM)?;
                out.push_int(keys::key(Kind::Count, top, root), p.messages.len() as u64)?;
                for m in &p.messages {
                    out.push_int(keys::key(Kind::MessageType, top, root), u64::from(m.kind))?;
                    self.split_message(m.kind, &m.payload, out)?;
                }
                out.push_int(keys::key(Kind::TailBits, top, root), p.tail_bits as u64)?;
                out.push_bytes(keys::key(Kind::Tail, top, root), &p.tail)
            }
            Err(e) => {
                self.report
                    .count(Scope::Packet, Fallback::PacketStoredRaw(e), data.len());
                out.push_int(keys::key(Kind::Form, top, root), RAW_FORM)?;
                out.push_int(keys::key(Kind::RawLen, top, root), data.len() as u64)?;
                out.push_bytes(keys::key(Kind::Raw, top, root), data)
            }
        }
    }

    fn split_message(
        &mut self,
        kind: u32,
        payload: &[u8],
        out: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError> {
        let top = Top::Message(kind);
        let root = Path::ROOT;
        let scope = Scope::Message(kind);
        let modelled = match kind {
            usercmd::USER_COMMANDS => self.split_user_commands(payload, out)?,
            stringtable::UPDATE => self.split_string_update(payload, out)?,
            _ => false,
        };
        if modelled {
            self.observe(|e| e.observe_message(kind, payload));
            return Ok(());
        }
        match self.tree(payload, lookup(schema::MESSAGE_SCHEMAS, kind), scope, 0) {
            Ok(tree) => {
                out.push_int(keys::key(Kind::Form, top, root), SPLIT_FORM)?;
                let form = match kind {
                    PACKET_ENTITIES => Some(self.split_entities(&tree, out)?),
                    _ => None,
                };
                self.emit(&tree, top, root, form == Some(EntityForm::Handed), out)?;
                let entity_layer_never_saw_it = form == Some(EntityForm::NotOffered);
                if entity_layer_never_saw_it {
                    self.observe(|e| e.observe_message(kind, payload));
                }
            }
            Err(e) => {
                self.report
                    .count(scope, Fallback::MessageStoredRaw(e), payload.len());
                out.push_int(keys::key(Kind::Form, top, root), RAW_FORM)?;
                out.push_int(keys::key(Kind::RawLen, top, root), payload.len() as u64)?;
                out.push_bytes(keys::key(Kind::Raw, top, root), payload)?;
            }
        }
        self.string_tables.observe(kind, payload);
        if kind != PACKET_ENTITIES {
            self.observe(|e| e.observe_message(kind, payload));
        }
        Ok(())
    }

    fn store_against_prediction(&mut self, key: ColumnKey, v: u64) -> u64 {
        match key {
            k if k == net_tick_key() => usercmd::zigzag(v.wrapping_sub(u64::from(self.frame_tick))),
            _ => v,
        }
    }

    fn restore_from_prediction(&mut self, key: ColumnKey, stored: u64) -> u64 {
        match key {
            k if k == net_tick_key() => {
                usercmd::unzigzag(stored).wrapping_add(u64::from(self.frame_tick))
            }
            _ => stored,
        }
    }

    fn observe(&mut self, f: impl FnOnce(&mut E) -> Result<(), ObserveError>) {
        if let Err(e) = f(&mut self.entity) {
            self.first_observe_error.get_or_insert(e);
        }
    }

    fn join_fields<'a>(
        &mut self,
        cols: &mut ColumnReader<'a>,
        top: Top,
        path: Path,
        schema: Option<u16>,
        depth: usize,
    ) -> Result<Vec<(u32, Rebuilt<'a>)>, JoinError> {
        let tags = keys::key(Kind::Tag, top, path);
        let mut fields = Vec::new();
        loop {
            let tag = cols.int(tags)?;
            if tag == END_OF_MESSAGE_TAG {
                return Ok(fields);
            }
            let as_bytes = tag & MESSAGE_FIELD_STORED_AS_BYTES != 0;
            let number = u32::try_from((tag & !MESSAGE_FIELD_STORED_AS_BYTES) >> 3)
                .map_err(|_| JoinError::invalid(Layer::Message, "tag"))?;
            let at = path.field(number);
            let value = match tag & 7 {
                0 => {
                    let key = keys::key(Kind::Varint, top, at);
                    Rebuilt::Varint(self.restore_from_prediction(key, cols.int(key)?))
                }
                1 => Rebuilt::Fixed64(read_fixed64(cols, keys::key(Kind::Fixed64, top, at))?),
                5 => Rebuilt::Fixed32(read_fixed32(cols, keys::key(Kind::Fixed32, top, at))?),
                7 => Rebuilt::BareTag,
                2 => match (
                    as_bytes,
                    self.special(schema, number),
                    child(schema, number),
                ) {
                    (false, Some(Special::PacketData), _) => Rebuilt::Len(self.join_packet(cols)?),
                    (false, Some(Special::SoundParams), _) => {
                        Rebuilt::Len(sound::join_packed_params(cols, top, at)?)
                    }
                    (false, Some(Special::EntityData), _)
                        if top == Top::Message(PACKET_ENTITIES)
                            && path == Path::ROOT
                            && self.entity_form_being_joined == Some(ENTITY_HANDED) =>
                    {
                        Rebuilt::EntityDataPending
                    }
                    (false, None, Some(c)) if depth < MAX_NESTING_DEPTH => {
                        let inner = self.join_fields(cols, top, at, Some(c), depth + 1)?;
                        Rebuilt::Len(encode(&inner)?)
                    }
                    _ => {
                        let n = cols.int(keys::key(Kind::Len, top, at))?;
                        let n = usize::try_from(n)
                            .map_err(|_| JoinError::invalid(Layer::Message, "length"))?;
                        Rebuilt::Borrowed(cols.bytes(keys::key(Kind::Bytes, top, at), n)?)
                    }
                },
                _ => return Err(JoinError::invalid(Layer::Message, "wire type")),
            };
            fields.push((number, value));
        }
    }

    fn join_packet(&mut self, cols: &mut ColumnReader<'_>) -> Result<Vec<u8>, JoinError> {
        let top = Top::Packet;
        let root = Path::ROOT;
        match cols.int(keys::key(Kind::Form, top, root))? {
            SPLIT_FORM => {
                let n = cols.int(keys::key(Kind::Count, top, root))?;
                let mut messages = Vec::new();
                for _ in 0..n {
                    let kind = u32::try_from(cols.int(keys::key(Kind::MessageType, top, root))?)
                        .map_err(|_| JoinError::invalid(Layer::Message, "message type"))?;
                    messages.push((kind, self.join_message(kind, cols)?));
                }
                let tail_bits = usize::try_from(cols.int(keys::key(Kind::TailBits, top, root))?)
                    .map_err(|_| JoinError::invalid(Layer::Message, "tail"))?;
                let tail = cols.bytes(keys::key(Kind::Tail, top, root), tail_bits.div_ceil(8))?;
                Ok(bits::write(messages, tail_bits, tail))
            }
            RAW_FORM => raw(cols, top),
            _ => Err(JoinError::invalid(Layer::Message, "packet form")),
        }
    }

    fn join_entities<'a>(
        &mut self,
        mut fields: Vec<(u32, Rebuilt<'a>)>,
        cols: &mut ColumnReader<'a>,
    ) -> Result<Vec<u8>, JoinError> {
        let form = self
            .entity_form_being_joined
            .take()
            .ok_or_else(|| JoinError::invalid(Layer::Message, "entity flag"))?;
        let mut from_entity = match form {
            ENTITY_HANDED => {
                let joined = self.entity.join(&entity_fields_of_joined(&fields), cols)?;
                (Some(joined.entity_data), joined.serialized_entities)
            }
            ENTITY_REFUSED | ENTITY_NOT_OFFERED => (None, None),
            _ => return Err(JoinError::invalid(Layer::Message, "entity flag")),
        };
        for (n, v) in fields.iter_mut() {
            if let Rebuilt::EntityDataPending = v {
                let taken = match *n {
                    ENTITY_DATA_FIELD => from_entity.0.take(),
                    _ => from_entity.1.take(),
                };
                *v = Rebuilt::Len(taken.ok_or(JoinError::invalid(
                    Layer::Message,
                    "entity layer gave no bytes",
                ))?);
            }
        }
        if from_entity != (None, None) {
            return Err(JoinError::invalid(
                Layer::Message,
                "entity layer gave bytes for a missing field",
            ));
        }
        let payload = encode(&fields)?;
        if form != ENTITY_HANDED {
            self.observe(|e| e.observe_message(PACKET_ENTITIES, &payload));
        }
        Ok(payload)
    }

    fn join_message(
        &mut self,
        kind: u32,
        cols: &mut ColumnReader<'_>,
    ) -> Result<Vec<u8>, JoinError> {
        let top = Top::Message(kind);
        let payload = match cols.int(keys::key(Kind::Form, top, Path::ROOT))? {
            SPLIT_FORM => {
                let message_schema = lookup(schema::MESSAGE_SCHEMAS, kind);
                self.entity_form_being_joined = match kind {
                    PACKET_ENTITIES => Some(cols.int(entity_form_key())?),
                    _ => None,
                };
                let fields = self.join_fields(cols, top, Path::ROOT, message_schema, 0)?;
                match kind {
                    PACKET_ENTITIES => self.join_entities(fields, cols)?,
                    _ => encode(&fields)?,
                }
            }
            RAW_FORM => raw(cols, top)?,
            usercmd::MODELLED_FORM => self.join_user_commands(cols)?,
            stringtable::MODELLED_FORM => self.join_string_update(cols)?,
            _ => return Err(JoinError::invalid(Layer::Message, "message form")),
        };
        self.string_tables.observe(kind, &payload);
        if kind != PACKET_ENTITIES {
            self.observe(|e| e.observe_message(kind, &payload));
        }
        Ok(payload)
    }
}

fn push_fixed32(out: &mut dyn ColumnWriter, key: ColumnKey, v: u32) -> Result<(), SplitError> {
    out.push_int(key, u64::from(v))
}

fn push_fixed64(out: &mut dyn ColumnWriter, key: ColumnKey, v: u64) -> Result<(), SplitError> {
    out.push_int(key, v)
}

fn read_fixed32(cols: &mut ColumnReader<'_>, key: ColumnKey) -> Result<u32, JoinError> {
    u32::try_from(cols.int(key)?)
        .map_err(|_| JoinError::invalid(Layer::Message, "fixed32 out of range"))
}

fn read_fixed64(cols: &mut ColumnReader<'_>, key: ColumnKey) -> Result<u64, JoinError> {
    cols.int(key)
}

fn raw(cols: &mut ColumnReader<'_>, top: Top) -> Result<Vec<u8>, JoinError> {
    let n = cols.int(keys::key(Kind::RawLen, top, Path::ROOT))?;
    let n = usize::try_from(n).map_err(|_| JoinError::invalid(Layer::Message, "raw length"))?;
    Ok(cols
        .bytes(keys::key(Kind::Raw, top, Path::ROOT), n)?
        .to_vec())
}

enum Rebuilt<'a> {
    Varint(u64),
    Fixed64(u64),
    Fixed32(u32),
    Len(Vec<u8>),
    Borrowed(&'a [u8]),
    BareTag,
    EntityDataPending,
}

fn encoded_len(fields: &[(u32, Rebuilt<'_>)]) -> usize {
    fields
        .iter()
        .map(|(number, v)| {
            let tag = wire::varint_len(u64::from(*number) << 3);
            tag + match v {
                Rebuilt::Varint(x) => wire::varint_len(*x),
                Rebuilt::Fixed64(_) => 8,
                Rebuilt::Fixed32(_) => 4,
                Rebuilt::Len(b) => wire::varint_len(b.len() as u64) + b.len(),
                Rebuilt::Borrowed(b) => wire::varint_len(b.len() as u64) + b.len(),
                Rebuilt::BareTag | Rebuilt::EntityDataPending => 0,
            }
        })
        .sum()
}

fn encode(fields: &[(u32, Rebuilt<'_>)]) -> Result<Vec<u8>, JoinError> {
    let mut out = Vec::with_capacity(encoded_len(fields));
    for (number, v) in fields {
        let value = match v {
            Rebuilt::Varint(x) => Value::Varint(*x),
            Rebuilt::Fixed64(x) => Value::Fixed64(*x),
            Rebuilt::Fixed32(x) => Value::Fixed32(*x),
            Rebuilt::Len(b) => Value::Len(b),
            Rebuilt::Borrowed(b) => Value::Len(b),
            Rebuilt::BareTag => Value::BareTag,
            Rebuilt::EntityDataPending => {
                return Err(JoinError::invalid(
                    Layer::Message,
                    "entity field left unfilled",
                ));
            }
        };
        wire::put_field(
            &mut out,
            &Field {
                number: *number,
                value,
            },
        );
    }
    Ok(out)
}

fn set_entity_field(pe: &mut PacketEntities, number: u32, v: u64) {
    match number {
        UPDATED_ENTRIES_FIELD => pe.updated_entries = v as i32,
        IS_DELTA_FIELD => pe.is_delta = v != 0,
        HAS_PVS_VIS_BITS_FIELD => pe.has_pvs_vis_bits = v as u32,
        _ => {}
    }
}

const ENTITY_DEFAULTS: PacketEntities = PacketEntities {
    updated_entries: 0,
    is_delta: false,
    has_pvs_vis_bits: 0,
};

fn entity_fields_of_tree(tree: &[(u32, Node<'_>)]) -> PacketEntities {
    let mut pe = ENTITY_DEFAULTS;
    for (n, node) in tree {
        if let Node::Scalar(Value::Varint(v)) = node {
            set_entity_field(&mut pe, *n, *v);
        }
    }
    pe
}

fn entity_fields_of_joined(fields: &[(u32, Rebuilt<'_>)]) -> PacketEntities {
    let mut pe = ENTITY_DEFAULTS;
    for (n, v) in fields {
        if let Rebuilt::Varint(x) = v {
            set_entity_field(&mut pe, *n, *x);
        }
    }
    pe
}

impl<E: EntityCodec> FrameCodec for MessageCodec<E> {
    fn split(
        &mut self,
        command: u32,
        tick: u32,
        body: &[u8],
        out: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError> {
        self.frame_tick = tick;
        let kind = command & !COMPRESSED_FLAG;
        let top = Top::Frame(kind);
        let scope = Scope::Frame(kind);
        match self.tree(body, lookup(schema::FRAME_SCHEMAS, kind), scope, 0) {
            Ok(tree) => {
                out.push_int(keys::key(Kind::Form, top, Path::ROOT), SPLIT_FORM)?;
                self.emit(&tree, top, Path::ROOT, false, out)?;
            }
            Err(e) => {
                self.report
                    .count(scope, Fallback::MessageStoredRaw(e), body.len());
                out.push_int(keys::key(Kind::Form, top, Path::ROOT), RAW_FORM)?;
                out.push_int(keys::key(Kind::RawLen, top, Path::ROOT), body.len() as u64)?;
                out.push_bytes(keys::key(Kind::Raw, top, Path::ROOT), body)?;
            }
        }
        self.observe(|e| e.observe_frame(kind, body));
        Ok(())
    }

    fn join(
        &mut self,
        command: u32,
        tick: u32,
        cols: &mut ColumnReader<'_>,
    ) -> Result<Vec<u8>, JoinError> {
        self.frame_tick = tick;
        let kind = command & !COMPRESSED_FLAG;
        let top = Top::Frame(kind);
        let body = match cols.int(keys::key(Kind::Form, top, Path::ROOT))? {
            SPLIT_FORM => {
                let frame_schema = lookup(schema::FRAME_SCHEMAS, kind);
                let fields = self.join_fields(cols, top, Path::ROOT, frame_schema, 0)?;
                encode(&fields)?
            }
            RAW_FORM => raw(cols, top)?,
            _ => return Err(JoinError::invalid(Layer::Message, "frame form")),
        };
        self.observe(|e| e.observe_frame(kind, &body));
        Ok(body)
    }
    fn finish(&mut self, out: &mut dyn ColumnWriter) -> Result<(), SplitError> {
        self.entity.finish(out)
    }
    fn column_name(&self, key: ColumnKey) -> Option<String> {
        match key.layer {
            Layer::Message => column_name(key),
            Layer::Entity => self.entity.column_name(key),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct RawEntityData;

const ENTITY_LEN: ColumnKey = ColumnKey {
    layer: Layer::Entity,
    id: 0,
};
const ENTITY_BYTES: ColumnKey = ColumnKey {
    layer: Layer::Entity,
    id: 1,
};
const SERIALIZED_LEN: ColumnKey = ColumnKey {
    layer: Layer::Entity,
    id: 2,
};
const SERIALIZED_BYTES: ColumnKey = ColumnKey {
    layer: Layer::Entity,
    id: 3,
};
const SERIALIZED_ABSENT: u64 = 0;

impl EntityCodec for RawEntityData {
    fn observe_frame(&mut self, _command: u32, _body: &[u8]) -> Result<(), ObserveError> {
        Ok(())
    }

    fn observe_message(&mut self, _message_type: u32, _payload: &[u8]) -> Result<(), ObserveError> {
        Ok(())
    }

    fn split(
        &mut self,
        _fields: &PacketEntities,
        entity_data: &[u8],
        serialized_entities: Option<&[u8]>,
        out: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError> {
        out.push_int(ENTITY_LEN, entity_data.len() as u64)?;
        out.push_bytes(ENTITY_BYTES, entity_data)?;
        out.push_int(
            SERIALIZED_LEN,
            serialized_entities.map_or(SERIALIZED_ABSENT, |s| s.len() as u64 + 1),
        )?;
        out.push_bytes(SERIALIZED_BYTES, serialized_entities.unwrap_or_default())
    }

    fn join(
        &mut self,
        _fields: &PacketEntities,
        cols: &mut ColumnReader<'_>,
    ) -> Result<Joined, JoinError> {
        let n = usize::try_from(cols.int(ENTITY_LEN)?)
            .map_err(|_| JoinError::invalid(Layer::Message, "entity length"))?;
        let entity_data = cols.bytes(ENTITY_BYTES, n)?.to_vec();
        let serialized_entities = match cols.int(SERIALIZED_LEN)? {
            SERIALIZED_ABSENT => None,
            n => {
                let n = usize::try_from(n - 1)
                    .map_err(|_| JoinError::invalid(Layer::Message, "serialized length"))?;
                Some(cols.bytes(SERIALIZED_BYTES, n)?.to_vec())
            }
        };
        Ok(Joined {
            entity_data,
            serialized_entities,
        })
    }
    fn finish(&mut self, _out: &mut dyn ColumnWriter) -> Result<(), SplitError> {
        Ok(())
    }
}

pub use keys::describe;

pub fn column_name(key: ColumnKey) -> Option<String> {
    let d = describe(key)?;
    let named = |table: &[(u32, u16)], t: u32| {
        lookup(table, t).and_then(|i| schema::MESSAGE_NAMES.get(usize::from(i)).copied())
    };
    let owner = match d.top {
        Top::Packet => "packet".to_string(),
        Top::Frame(c) => match named(schema::FRAME_SCHEMAS, c) {
            Some(n) => n.to_string(),
            None => format!("frame {c}"),
        },
        Top::Message(t) => match named(schema::MESSAGE_SCHEMAS, t) {
            Some(n) => format!("{n} ({t})"),
            None => format!("message {t}"),
        },
    };
    let kind = d.kind.map_or_else(
        || "unknown".to_string(),
        |k| format!("{k:?}").to_lowercase(),
    );
    let path = key.id & keys::PATH_HASH_MASK;
    Some(match path {
        0 => format!("{owner} {kind} root"),
        p => format!("{owner} {kind} {p:010x}"),
    })
}

#[cfg(test)]
mod tests;

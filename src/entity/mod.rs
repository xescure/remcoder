pub mod bits;
mod group;
mod path;
mod predict;
pub mod walk;

use pbdems2::demo::command;
use pbdems2::entity::{ClassInfo, SerializerContainer};

use crate::adapter::{DECODE_PROFILE, SVC_PACKET_ENTITIES, decode_class_info, decode_send_tables};
use crate::columns::{
    ColumnKey, ColumnReader, ColumnWriter, Columns, JoinError, Layer, SplitError,
};
use crate::pb::{self, Val};
use bits::{Discard, Join, Sink, Site, Source, Split};
use group::{Grouped, SERIES_LENGTHS_FLAG, SeriesKey, Stash};
use predict::{Kind, Model, Predict, Unpredict};
use walk::{Fixed, Schema, WalkState, walk_packet_entities};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketEntities {
    pub updated_entries: i32,
    pub is_delta: bool,
    pub has_pvs_vis_bits: u32,
}

mod packet_entities_field {
    pub const UPDATED_ENTRIES: u32 = 2;
    pub const LEGACY_IS_DELTA: u32 = 3;
    pub const ENTITY_DATA: u32 = 7;
    pub const SERIALIZED_ENTITIES: u32 = 13;
    pub const HAS_PVS_VIS_BITS: u32 = 16;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joined {
    pub entity_data: Vec<u8>,
    pub serialized_entities: Option<Vec<u8>>,
}

pub trait EntityCodec {
    fn observe_frame(&mut self, command: u32, body: &[u8]) -> Result<(), ObserveError>;
    fn observe_message(&mut self, message_type: u32, payload: &[u8]) -> Result<(), ObserveError>;
    fn split(
        &mut self,
        fields: &PacketEntities,
        entity_data: &[u8],
        serialized_entities: Option<&[u8]>,
        out: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError>;
    fn join(
        &mut self,
        fields: &PacketEntities,
        cols: &mut ColumnReader<'_>,
    ) -> Result<Joined, JoinError>;
    fn finish(&mut self, out: &mut dyn ColumnWriter) -> Result<(), SplitError>;
    fn column_name(&self, _key: ColumnKey) -> Option<String> {
        None
    }
}

#[derive(Debug, PartialEq)]
pub enum WalkError {
    Truncated,
    NonCanonicalVarint,
    BadFieldOp,
    BadFieldPath,
    BadHeader,
    UnknownEntity,
    UnknownClass,
    UnsupportedDecoder,
    LimitExceeded,
    TokenOutOfRange,
    PartialByte,
    Read(JoinError),
    Write(String),
}

impl std::fmt::Display for WalkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(e) => write!(f, "{e}"),
            Self::Write(e) => write!(f, "{e}"),
            other => write!(f, "{other:?}"),
        }
    }
}

#[derive(Debug)]
pub enum Refusal {
    NoSchema,
    Walk(WalkError),
    Mismatch(Option<WalkError>),
    ColumnChangesKind,
    Poisoned,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSchema => write!(f, "no send tables or class info yet"),
            Self::Walk(e) => write!(f, "parse: {e}"),
            Self::Mismatch(Some(e)) => write!(f, "rebuild failed: {e}"),
            Self::Mismatch(None) => write!(f, "rebuild differs"),
            Self::ColumnChangesKind => write!(f, "a series column would change its kind"),
            Self::Poisoned => write!(f, "poisoned by an earlier parse error"),
        }
    }
}

impl From<Refusal> for SplitError {
    fn from(refusal: Refusal) -> Self {
        SplitError::unsupported(Layer::Entity, refusal.to_string())
    }
}

#[derive(Debug)]
pub enum ObserveError {
    Adapter(crate::adapter::Error),
    Parser(pbdems2::Error),
}

impl std::fmt::Display for ObserveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Adapter(e) => write!(f, "entity layer: {e}"),
            Self::Parser(e) => write!(f, "entity layer: {e}"),
        }
    }
}

impl std::error::Error for ObserveError {}

impl From<crate::adapter::Error> for ObserveError {
    fn from(e: crate::adapter::Error) -> Self {
        Self::Adapter(e)
    }
}

impl From<pbdems2::Error> for ObserveError {
    fn from(e: pbdems2::Error) -> Self {
        Self::Parser(e)
    }
}

const PART_BITS: u32 = 16;

pub fn column_key(site: Site) -> ColumnKey {
    ColumnKey::new(
        Layer::Entity,
        u64::from(site.group) << PART_BITS | u64::from(site.part),
    )
}

mod serialized {
    use super::{ColumnKey, Fixed, Site, column_key};

    pub const ABSENT: u64 = 0;
    pub const DERIVED: u64 = 1;
    pub const STORED: u64 = 2;

    pub fn form() -> ColumnKey {
        column_key(Site::new(Fixed::SerializedEntities as u32, 0))
    }
    pub fn length() -> ColumnKey {
        column_key(Site::new(Fixed::SerializedEntities as u32, 1))
    }
    pub fn bytes() -> ColumnKey {
        column_key(Site::new(Fixed::SerializedEntities as u32, 2))
    }
}

fn bit_length_varints(lengths: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(lengths.len() * 2);
    for &len in lengths {
        let mut v = len;
        while v >= 0x80 {
            out.push((v as u8 & 0x7f) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }
    out
}

type PendingSeriesRow = (ColumnKey, Kind, SeriesKey, u64);

type PendingValue = (ColumnKey, u64);

struct ColumnSink<'a> {
    pending_values: &'a mut Vec<PendingValue>,
    pending_series_rows: &'a mut Vec<PendingSeriesRow>,
}

impl Sink for ColumnSink<'_> {
    fn put(&mut self, site: Site, value: u64) -> Result<(), WalkError> {
        let key = column_key(site);
        match site.stored_per_series {
            true => {
                self.pending_series_rows
                    .push((key, Kind::of(&site), (site.ent, site.slot), value));
                Ok(())
            }
            false => {
                self.pending_values.push((key, value));
                Ok(())
            }
        }
    }
}

enum Grouping<'a> {
    JoinSideRegrouped(&'a mut Grouped),
    SplitCheckInWalkOrder {
        rows: &'a [PendingSeriesRow],
        next: usize,
        values: &'a [PendingValue],
        next_value: usize,
    },
}

struct ColumnSource<'a, 'b> {
    cols: &'a mut ColumnReader<'b>,
    grouping: Grouping<'a>,
}

impl Source for ColumnSource<'_, '_> {
    fn take(&mut self, site: Site) -> Result<u64, WalkError> {
        let key = column_key(site);
        let series = (site.ent, site.slot);
        match (&mut self.grouping, site.stored_per_series) {
            (Grouping::JoinSideRegrouped(_), false) => self.cols.int(key).map_err(WalkError::Read),
            (
                Grouping::SplitCheckInWalkOrder {
                    values, next_value, ..
                },
                false,
            ) => match values.get(*next_value) {
                Some(&(k, value)) if k == key => {
                    *next_value += 1;
                    Ok(value)
                }
                _ => Err(WalkError::Read(JoinError::Exhausted(key))),
            },
            (Grouping::JoinSideRegrouped(grouped), true) => {
                grouped.take(self.cols, key, Kind::of(&site), series)
            }
            (Grouping::SplitCheckInWalkOrder { rows, next, .. }, true) => match rows.get(*next) {
                Some(&(k, _, s, value)) if k == key && s == series => {
                    *next += 1;
                    Ok(value)
                }
                _ => Err(WalkError::Read(JoinError::Exhausted(key))),
            },
        }
    }
}

#[derive(Clone, Default)]
struct Side {
    walk: WalkState,
    model: Model,
}

impl Side {
    fn advance_over_raw_message(
        &mut self,
        schema: Option<&Schema<'_>>,
        fields: &PacketEntities,
        data: &[u8],
    ) -> Result<(), WalkError> {
        let schema = schema.ok_or(WalkError::UnknownClass)?;
        let sink = Predict {
            model: &mut self.model,
            inner: Discard,
        };
        walk_packet_entities(&mut Split::new(data, sink), &mut self.walk, schema, fields)
    }

    fn rebuild(
        &mut self,
        schema: &Schema<'_>,
        fields: &PacketEntities,
        cols: &mut ColumnReader<'_>,
        grouping: Grouping<'_>,
    ) -> Result<Joined, WalkError> {
        let source = Unpredict {
            model: &mut self.model,
            inner: ColumnSource {
                cols: &mut *cols,
                grouping,
            },
        };
        let mut join = Join::new(source);
        walk_packet_entities(&mut join, &mut self.walk, schema, fields)?;
        if let Grouping::SplitCheckInWalkOrder {
            rows,
            next,
            values,
            next_value,
        } = &join.source.inner.grouping
            && (*next != rows.len() || *next_value != values.len())
        {
            return Err(WalkError::TokenOutOfRange);
        }
        let entity_data = join.out.into_bytes()?;
        let serialized_entities = match cols.int(serialized::form()).map_err(WalkError::Read)? {
            serialized::ABSENT => None,
            serialized::DERIVED => Some(bit_length_varints(&self.walk.payload_bit_lengths)),
            serialized::STORED => {
                let n = cols.count(serialized::length()).map_err(WalkError::Read)?;
                Some(
                    cols.bytes(serialized::bytes(), n)
                        .map_err(WalkError::Read)?
                        .to_vec(),
                )
            }
            _ => return Err(WalkError::TokenOutOfRange),
        };
        Ok(Joined {
            entity_data,
            serialized_entities,
        })
    }
}

#[derive(Default)]
pub struct Entities {
    serializers: Option<SerializerContainer>,
    classes: Option<ClassInfo>,
    state: Side,
    split_side_mirror_of_join_state: Side,
    mirror_behind_state: bool,
    poisoned_until_full_update: bool,
    split_side_stash: Stash,
    join_side_grouped: Grouped,
    reused_split_rows: Vec<PendingSeriesRow>,
    reused_split_values: Vec<PendingValue>,
}

fn schema<'a>(
    classes: &'a Option<ClassInfo>,
    serializers: &'a Option<SerializerContainer>,
) -> Option<Schema<'a>> {
    Some(Schema {
        classes: classes.as_ref()?,
        serializers: serializers.as_ref()?,
    })
}

impl Entities {
    pub fn new() -> Self {
        Self::default()
    }

    fn advance_or_poison(&mut self, fields: &PacketEntities, data: &[u8]) {
        let schema = schema(&self.classes, &self.serializers);
        let advanced = self
            .state
            .advance_over_raw_message(schema.as_ref(), fields, data);
        if advanced.is_err() {
            self.poisoned_until_full_update = true;
        }
    }

    fn clear_poison_on_full_update(&mut self, fields: &PacketEntities) {
        if !fields.is_delta {
            self.poisoned_until_full_update = false;
        }
    }

    fn accept(
        &mut self,
        scratch: Columns,
        values: &[PendingValue],
        rows: &[PendingSeriesRow],
        out: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError> {
        for &(key, kind, series, value) in rows {
            self.split_side_stash.push(key, kind, series, value);
        }
        values
            .iter()
            .try_for_each(|&(key, value)| out.push_int(key, value))?;
        out.append_columns(scratch)
    }

    pub fn column_name(&self, id: u64) -> String {
        let lengths = id & SERIES_LENGTHS_FLAG != 0;
        let id = id & !SERIES_LENGTHS_FLAG;
        let group = (id >> PART_BITS) as u32;
        let part = (id & 0xffff) as u16;
        const FIXED_GROUP_NAMES: [&str; 8] = [
            "index delta",
            "command",
            "pvs bits",
            "create class",
            "create serial",
            "create extra",
            "trailer",
            "serialized_entities",
        ];
        let base = match FIXED_GROUP_NAMES.get(group as usize) {
            Some(name) => (*name).to_string(),
            None => self
                .state
                .walk
                .group_name(group)
                .map_or_else(|| format!("group {group}"), str::to_string),
        };
        let selector = match part & bits::SELECTOR {
            0 => "",
            _ => " selector",
        };
        let part = part & !bits::SELECTOR;
        let suffix = if lengths { " series lengths" } else { "" };
        match part {
            0 => format!("{base}{selector}{suffix}"),
            p => format!("{base} #{p}{selector}{suffix}"),
        }
    }

    fn split_message(
        &mut self,
        fields: &PacketEntities,
        data: &[u8],
        serialized_entities: Option<&[u8]>,
        out: &mut dyn ColumnWriter,
    ) -> Result<(), Refusal> {
        if self.mirror_behind_state {
            self.split_side_mirror_of_join_state.clone_from(&self.state);
            self.mirror_behind_state = false;
        }
        self.clear_poison_on_full_update(fields);
        if self.poisoned_until_full_update {
            self.advance_or_poison(fields, data);
            let _ = self
                .split_side_mirror_of_join_state
                .advance_over_raw_message(
                    schema(&self.classes, &self.serializers).as_ref(),
                    fields,
                    data,
                );
            return Err(Refusal::Poisoned);
        }
        let Some(schema) = schema(&self.classes, &self.serializers) else {
            self.poisoned_until_full_update = true;
            return Err(Refusal::NoSchema);
        };
        let mut scratch = Columns::default();
        let mut rows = std::mem::take(&mut self.reused_split_rows);
        rows.clear();
        let mut values = std::mem::take(&mut self.reused_split_values);
        values.clear();
        let sink = Predict {
            model: &mut self.state.model,
            inner: ColumnSink {
                pending_values: &mut values,
                pending_series_rows: &mut rows,
            },
        };
        let walked = walk_packet_entities(
            &mut Split::new(data, sink),
            &mut self.state.walk,
            &schema,
            fields,
        );
        if let Err(e) = walked {
            self.poisoned_until_full_update = true;
            self.split_side_mirror_of_join_state.clone_from(&self.state);
            return Err(Refusal::Walk(e));
        }
        let derived = bit_length_varints(&self.state.walk.payload_bit_lengths);
        let form = match serialized_entities {
            None => serialized::ABSENT,
            Some(given) if given == derived => serialized::DERIVED,
            Some(given) => {
                let stored = scratch
                    .push_int(serialized::length(), given.len() as u64)
                    .and_then(|()| scratch.push_bytes(serialized::bytes(), given));
                stored.map_err(|e| Refusal::Walk(WalkError::Write(e.to_string())))?;
                serialized::STORED
            }
        };
        scratch
            .push_int(serialized::form(), form)
            .map_err(|e| Refusal::Walk(WalkError::Write(e.to_string())))?;

        let mut reader = ColumnReader::new(&scratch);
        let pending = Grouping::SplitCheckInWalkOrder {
            rows: &rows,
            next: 0,
            values: &values,
            next_value: 0,
        };
        let rebuilt =
            self.split_side_mirror_of_join_state
                .rebuild(&schema, fields, &mut reader, pending);
        let complete = reader.finish().map_err(WalkError::Read);
        let one_kind_per_column = self
            .split_side_stash
            .keeps_one_kind_per_column(rows.iter().map(|&(key, kind, _, _)| (key, kind)));
        let decided = match (rebuilt, complete) {
            (Ok(_), Ok(())) if !one_kind_per_column => {
                self.split_side_mirror_of_join_state.clone_from(&self.state);
                Err(Refusal::ColumnChangesKind)
            }
            (Ok(joined), Ok(()))
                if joined.entity_data == data
                    && joined.serialized_entities.as_deref() == serialized_entities =>
            {
                self.accept(scratch, &values, &rows, out)
                    .map_err(|e| Refusal::Walk(WalkError::Write(e.to_string())))
            }
            (rebuilt, complete) => {
                self.split_side_mirror_of_join_state.clone_from(&self.state);
                Err(Refusal::Mismatch(rebuilt.err().or(complete.err())))
            }
        };
        self.reused_split_rows = rows;
        self.reused_split_values = values;
        decided
    }
}

pub fn parse_packet_entities(payload: &[u8]) -> (PacketEntities, &[u8], Option<&[u8]>) {
    let mut fields = PacketEntities {
        updated_entries: 0,
        is_delta: false,
        has_pvs_vis_bits: 0,
    };
    let mut data: &[u8] = &[];
    let mut serialized = None;
    use packet_entities_field as field;
    for (f, v) in pb::fields(payload) {
        match (f, v) {
            (field::UPDATED_ENTRIES, Val::Varint(x)) => fields.updated_entries = x as i32,
            (field::LEGACY_IS_DELTA, Val::Varint(x)) => fields.is_delta = x != 0,
            (field::ENTITY_DATA, Val::Bytes(b)) => data = b,
            (field::SERIALIZED_ENTITIES, Val::Bytes(b)) => serialized = Some(b),
            (field::HAS_PVS_VIS_BITS, Val::Varint(x)) => fields.has_pvs_vis_bits = x as u32,
            _ => {}
        }
    }
    (fields, data, serialized)
}

impl EntityCodec for Entities {
    fn observe_frame(&mut self, cmd: u32, body: &[u8]) -> Result<(), ObserveError> {
        match cmd as i32 {
            command::SEND_TABLES => {
                self.serializers = Some(SerializerContainer::parse(
                    decode_send_tables(body)?,
                    DECODE_PROFILE,
                )?);
                self.state.walk.schema_changed();
                self.split_side_mirror_of_join_state.walk.schema_changed();
            }
            command::CLASS_INFO => {
                self.classes = Some(ClassInfo::try_from_entries(decode_class_info(body)?)?);
                self.state.walk.schema_changed();
                self.split_side_mirror_of_join_state.walk.schema_changed();
            }
            _ => {}
        }
        Ok(())
    }

    fn observe_message(&mut self, message_type: u32, payload: &[u8]) -> Result<(), ObserveError> {
        if message_type == SVC_PACKET_ENTITIES {
            let (fields, data, _) = parse_packet_entities(payload);
            self.clear_poison_on_full_update(&fields);
            self.advance_or_poison(&fields, data);
            self.mirror_behind_state = true;
        }
        Ok(())
    }

    fn split(
        &mut self,
        fields: &PacketEntities,
        data: &[u8],
        serialized_entities: Option<&[u8]>,
        out: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError> {
        Ok(self.split_message(fields, data, serialized_entities, out)?)
    }

    fn join(
        &mut self,
        fields: &PacketEntities,
        cols: &mut ColumnReader<'_>,
    ) -> Result<Joined, JoinError> {
        self.clear_poison_on_full_update(fields);
        if self.poisoned_until_full_update {
            return Err(JoinError::invalid(
                Layer::Entity,
                Refusal::Poisoned.to_string(),
            ));
        }
        let schema = schema(&self.classes, &self.serializers)
            .ok_or_else(|| JoinError::invalid(Layer::Entity, Refusal::NoSchema.to_string()))?;
        let grouping = Grouping::JoinSideRegrouped(&mut self.join_side_grouped);
        self.state
            .rebuild(&schema, fields, cols, grouping)
            .map_err(|e| match e {
                WalkError::Read(e) => e,
                other => JoinError::invalid(Layer::Entity, other.to_string()),
            })
    }

    fn finish(&mut self, out: &mut dyn ColumnWriter) -> Result<(), SplitError> {
        self.split_side_stash.finish(out)
    }
    fn column_name(&self, key: ColumnKey) -> Option<String> {
        Some(Entities::column_name(self, key.id))
    }
}

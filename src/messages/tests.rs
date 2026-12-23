use super::*;
use crate::columns::{ColumnReader, ColumnWriter, Columns};

pub(super) fn field(out: &mut Vec<u8>, number: u32, value: Value<'_>) {
    wire::put_field(out, &Field { number, value });
}

pub(super) fn packet_frame(
    messages: Vec<(u32, Vec<u8>)>,
    tail_bits: usize,
    tail: &[u8],
) -> Vec<u8> {
    let data = bits::write(messages, tail_bits, tail);
    let mut body = Vec::new();
    field(&mut body, 3, Value::Len(&data));
    body
}

fn sample_frames() -> Vec<(u32, Vec<u8>)> {
    let mut tick = Vec::new();
    field(&mut tick, 1, Value::Varint(1234));
    field(&mut tick, 4, Value::Fixed32(0x3f80_0000));
    let mut entities = Vec::new();
    field(&mut entities, 1, Value::Varint(16384));
    field(&mut entities, 2, Value::Varint(3));
    field(&mut entities, 7, Value::Len(&[1, 2, 3, 4, 5]));
    field(&mut entities, 12, Value::Varint(99));
    field(&mut entities, 13, Value::Len(&[0x13, 0x13]));
    let mut twice = Vec::new();
    field(&mut twice, 7, Value::Len(&[9]));
    field(&mut twice, 7, Value::Len(&[8]));
    let mut baseline = Vec::new();
    field(&mut baseline, 1, Value::Varint(7));
    field(&mut entities, 15, Value::Len(&baseline));
    let nested_message_field_that_is_not_a_message = [0xff];
    field(
        &mut entities,
        15,
        Value::Len(&nested_message_field_that_is_not_a_message),
    );
    let long_varint = vec![0x08, 0x80, 0x00];
    let unknown_type = vec![0x0a, 0x02, b'h', b'i'];
    let mut full = Vec::new();
    let mut table = Vec::new();
    field(&mut table, 1, Value::Len(b"userinfo"));
    let mut tables = Vec::new();
    field(&mut tables, 1, Value::Len(&table));
    field(&mut full, 1, Value::Len(&tables));
    field(
        &mut full,
        2,
        Value::Len(&packet_frame(vec![(4, tick.clone())], 0, &[])),
    );
    let mut header = Vec::new();
    field(&mut header, 1, Value::Len(b"PBDEMS2"));
    field(&mut header, 2, Value::Varint(u64::MAX));
    vec![
        (1, header),
        (
            7 | 64,
            packet_frame(vec![(4, tick.clone()), (55, entities.clone())], 3, &[0b101]),
        ),
        (
            7,
            packet_frame(
                vec![
                    (4, long_varint),
                    (9999, unknown_type),
                    (55, entities),
                    (55, twice),
                ],
                0,
                &[],
            ),
        ),
        (13, full),
        (8, packet_frame(vec![], 7, &[0x7f])),
        (2, vec![0x08, 0x80, 0x00]),
        (0, Vec::new()),
    ]
}

pub(super) fn round_trip(frames: &[(u32, Vec<u8>)]) -> (Columns, Report) {
    let mut cols = Columns::default();
    let mut codec = MessageCodec::new(RawEntityData);
    for (cmd, body) in frames {
        codec.split(*cmd, 0, body, &mut cols).unwrap();
    }
    let mut reader = ColumnReader::new(&cols);
    let mut codec2 = MessageCodec::new(RawEntityData);
    for (cmd, body) in frames {
        assert_eq!(
            &codec2.join(*cmd, 0, &mut reader).unwrap(),
            body,
            "frame {cmd}"
        );
    }
    reader.finish().unwrap();
    let report = codec.report().clone();
    (cols, report)
}

#[test]
fn synthetic_frames_rebuild_exactly() {
    let (cols, report) = round_trip(&sample_frames());
    let raw = |s| {
        report
            .fallbacks
            .iter()
            .filter(|((sc, _), _)| *sc == s)
            .map(|(_, c)| c.0)
            .sum::<u64>()
    };
    assert_eq!(raw(Scope::Message(4)), 1);
    assert_eq!(raw(Scope::Frame(2)), 1);
    assert_eq!(raw(Scope::Message(55)), 2);
    assert_eq!(
        cols.0.get(&ENTITY_BYTES),
        Some(&crate::columns::Column::Bytes(vec![
            1, 2, 3, 4, 5, 1, 2, 3, 4, 5
        ]))
    );
}

#[test]
fn bad_packet_goes_raw() {
    let type_3_with_a_longer_selector_than_needed = [0x13, 0x00, 0x00];
    let mut body = Vec::new();
    field(
        &mut body,
        3,
        Value::Len(&type_3_with_a_longer_selector_than_needed),
    );
    let (_, report) = round_trip(&[(7, body)]);
    assert_eq!(
        report.fallbacks.keys().next(),
        Some(&(
            Scope::Packet,
            Fallback::PacketStoredRaw(bits::PacketError::LongType)
        ))
    );
}

#[test]
fn join_refuses_short_columns() {
    let frames = sample_frames();
    let mut cols = Columns::default();
    let mut codec = MessageCodec::new(RawEntityData);
    for (cmd, body) in &frames {
        codec.split(*cmd, 0, body, &mut cols).unwrap();
    }
    let mut reader = ColumnReader::new(&cols);
    let mut codec2 = MessageCodec::new(RawEntityData);
    let (cmd, _) = &frames[0];
    codec2.join(*cmd, 0, &mut reader).unwrap();
    assert!(reader.finish().is_err());
}

#[test]
fn column_kinds_follow_key_kinds() {
    let (cols, _) = round_trip(&sample_frames());
    for (key, col) in &cols.0 {
        if let Some(d) = describe(*key) {
            let kind = d.kind.unwrap();
            assert_eq!(
                kind.is_bytes(),
                matches!(col, crate::columns::Column::Bytes(_)),
                "{key:?}"
            );
        }
    }
}

#[derive(Default)]
struct RefusesEveryOtherAndRecordsObserved {
    calls: u32,
    observed_55: Vec<Vec<u8>>,
}

impl EntityCodec for RefusesEveryOtherAndRecordsObserved {
    fn observe_frame(&mut self, _: u32, _: &[u8]) -> Result<(), ObserveError> {
        Ok(())
    }
    fn observe_message(&mut self, t: u32, payload: &[u8]) -> Result<(), ObserveError> {
        if t == PACKET_ENTITIES {
            self.observed_55.push(payload.to_vec());
        }
        Ok(())
    }
    fn split(
        &mut self,
        f: &PacketEntities,
        data: &[u8],
        serialized: Option<&[u8]>,
        out: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError> {
        self.calls += 1;
        assert_eq!((f.updated_entries, f.is_delta), (3, false));
        match self.calls % 2 {
            0 => Err(SplitError::unsupported(Layer::Entity, "test refusal")),
            _ => RawEntityData.split(f, data, serialized, out),
        }
    }
    fn join(
        &mut self,
        f: &PacketEntities,
        cols: &mut ColumnReader<'_>,
    ) -> Result<Joined, JoinError> {
        RawEntityData.join(f, cols)
    }
    fn finish(&mut self, _: &mut dyn ColumnWriter) -> Result<(), SplitError> {
        Ok(())
    }
}

#[test]
fn refused_entity_data_is_stored_raw_and_observed_on_join() {
    let frames = sample_frames();
    let mut cols = Columns::default();
    let mut codec = MessageCodec::new(RefusesEveryOtherAndRecordsObserved::default());
    for (cmd, body) in &frames {
        codec.split(*cmd, 0, body, &mut cols).unwrap();
    }
    let not_offered_only = 1;
    assert_eq!(codec.entity().observed_55.len(), not_offered_only);
    let mut reader = ColumnReader::new(&cols);
    let mut codec2 = MessageCodec::new(RefusesEveryOtherAndRecordsObserved::default());
    for (cmd, body) in &frames {
        assert_eq!(&codec2.join(*cmd, 0, &mut reader).unwrap(), body);
    }
    reader.finish().unwrap();
    let refused_and_not_offered = 2;
    assert_eq!(codec2.entity().observed_55.len(), refused_and_not_offered);
}

fn user_command(slot: u64, cmd: u64, tick: u64, inner_field: u32, inner: &[u8]) -> Vec<u8> {
    let mut c = Vec::new();
    field(&mut c, inner_field, Value::Len(inner));
    field(&mut c, 2, Value::Varint(cmd));
    field(&mut c, 3, Value::Varint(slot));
    field(&mut c, 4, Value::Varint(tick + 2641));
    field(&mut c, 5, Value::Varint(tick + 3));
    let mut m = Vec::new();
    field(&mut m, 1, Value::Len(&c));
    m
}

#[test]
fn user_commands_rebuild_exactly() {
    let mut angles = Vec::new();
    field(&mut angles, 1, Value::Fixed32(12.5f32.to_bits()));
    field(&mut angles, 2, Value::Fixed32(0.1f32.to_bits()));
    let mut base = Vec::new();
    field(&mut base, 2, Value::Varint(103));
    field(&mut base, 4, Value::Len(&angles));
    field(&mut base, 10, Value::Varint(1_234_567));
    let mut full = Vec::new();
    field(&mut full, 1, Value::Len(&base));
    let mut delta_base = Vec::new();
    field(&mut delta_base, 2, Value::Varint(104));
    wire::put_tag(&mut delta_base, 5, 7);
    let mut delta = Vec::new();
    field(&mut delta, 1, Value::Len(&delta_base));
    field(&mut delta, 10, Value::Varint(u64::MAX));
    let messages = vec![
        (usercmd_type(), user_command(0, 7, 100, 1, &full)),
        (usercmd_type(), user_command(0, 8, 101, 6, &delta)),
        (usercmd_type(), user_command(1, 50, 101, 6, &[0xff])),
    ];
    let (cols, report) = round_trip(&[(7, packet_frame(messages, 0, &[]))]);
    assert!(report.fallbacks.is_empty(), "{report:?}");
    let forms = cols
        .0
        .get(&keys::key(Kind::Form, keys::Top::Message(76), Path::ROOT));
    assert_eq!(forms, Some(&crate::columns::Column::Ints(vec![2, 2, 0])));
}

fn usercmd_type() -> u32 {
    usercmd::USER_COMMANDS
}

#[test]
fn columns_have_short_names() {
    let form = keys::key(Kind::Form, keys::Top::Message(45), Path::ROOT);
    assert_eq!(
        column_name(form).as_deref(),
        Some("CSVCMsg_UpdateStringTable (45) form root")
    );
    let other = ColumnKey {
        layer: Layer::Entity,
        id: 0,
    };
    assert_eq!(column_name(other), None);
}

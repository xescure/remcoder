use crate::columns::{ColumnKey, ColumnReader, ColumnWriter, JoinError, Layer, SplitError};
use crate::entity::Entities;
use crate::messages::{MessageCodec, RawEntityData};

pub trait FrameCodec {
    fn split(
        &mut self,
        frame_kind: u32,
        tick: u32,
        decompressed_body: &[u8],
        empty_frame_columns: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError>;

    fn join(
        &mut self,
        frame_kind: u32,
        tick: u32,
        cols: &mut ColumnReader<'_>,
    ) -> Result<Vec<u8>, JoinError>;

    fn finish(
        &mut self,
        _columns_after_last_frame: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError> {
        Ok(())
    }

    fn column_name(&self, _key: ColumnKey) -> Option<String> {
        None
    }

    fn state_is_untouched_by_a_frame_it_refuses(&self) -> bool {
        false
    }
}

pub mod column {
    use super::{ColumnKey, Layer};

    pub const BODIES: ColumnKey = ColumnKey::new(Layer::Raw, 0);
    pub const LENGTHS: ColumnKey = ColumnKey::new(Layer::Raw, 1);
}

#[derive(Debug, Default)]
pub struct RawCodec;

impl FrameCodec for RawCodec {
    fn split(
        &mut self,
        _command: u32,
        _tick: u32,
        body: &[u8],
        out: &mut dyn ColumnWriter,
    ) -> Result<(), SplitError> {
        out.push_int(column::LENGTHS, body.len() as u64)?;
        out.push_bytes(column::BODIES, body)
    }

    fn join(
        &mut self,
        _command: u32,
        _tick: u32,
        cols: &mut ColumnReader<'_>,
    ) -> Result<Vec<u8>, JoinError> {
        let len = cols.count(column::LENGTHS)?;
        Ok(cols.bytes(column::BODIES, len)?.to_vec())
    }

    fn state_is_untouched_by_a_frame_it_refuses(&self) -> bool {
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Raw,
    Messages,
    Entities,
}

impl Level {
    pub const ALL: [Level; 3] = [Level::Raw, Level::Messages, Level::Entities];
    pub const HIGHEST: Level = Level::Entities;

    pub const fn code(self) -> u8 {
        match self {
            Level::Raw => 0,
            Level::Messages => 1,
            Level::Entities => 2,
        }
    }

    pub fn from_code(code: u8) -> Option<Level> {
        Level::ALL.into_iter().find(|level| level.code() == code)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Level::Raw => "raw",
            Level::Messages => "messages",
            Level::Entities => "entities",
        }
    }

    pub fn ladder(self) -> impl Iterator<Item = Level> {
        Level::ALL
            .into_iter()
            .rev()
            .filter(move |&level| level <= self)
    }
}

pub type CodecFactory<'a> = &'a (dyn Fn(Level) -> Option<Box<dyn FrameCodec>> + Sync);

pub const BUILT_IN: CodecFactory<'static> = &codec_for;

pub fn codec_for(level: Level) -> Option<Box<dyn FrameCodec>> {
    match level {
        Level::Raw => Some(Box::new(RawCodec)),
        Level::Messages => Some(Box::new(MessageCodec::new(RawEntityData))),
        Level::Entities => Some(Box::new(MessageCodec::new(Entities::new()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::columns::Columns;

    #[test]
    fn raw_codec_gives_bodies_back_in_order() {
        let bodies: [&[u8]; 4] = [b"first", b"", b"third body", &[0xff; 300]];
        let mut columns = Columns::default();
        for body in bodies {
            RawCodec.split(7, 0, body, &mut columns).unwrap();
        }
        let mut reader = ColumnReader::new(&columns);
        for body in bodies {
            assert_eq!(RawCodec.join(7, 0, &mut reader).unwrap(), body);
        }
        reader.finish().unwrap();
        assert_eq!(
            RawCodec.join(7, 0, &mut ColumnReader::new(&Columns::default())),
            Err(JoinError::Exhausted(column::LENGTHS))
        );
    }

    #[test]
    fn ladder_steps_down_from_the_level_asked_for() {
        let ladder = |level: Level| level.ladder().collect::<Vec<_>>();
        assert_eq!(
            ladder(Level::Entities),
            [Level::Entities, Level::Messages, Level::Raw]
        );
        assert_eq!(ladder(Level::Messages), [Level::Messages, Level::Raw]);
        assert_eq!(ladder(Level::Raw), [Level::Raw]);
        for level in Level::ALL {
            assert_eq!(Level::from_code(level.code()), Some(level));
        }
        assert_eq!(Level::from_code(3), None);
        assert!(codec_for(Level::Raw).is_some());
    }
}

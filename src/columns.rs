use std::collections::BTreeMap;
use std::fmt;

use rustc_hash::FxHashMap;
use thiserror::Error;

use crate::varint;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layer {
    Container,
    Snappy,
    Raw,
    Message,
    Entity,
}

impl Layer {
    pub const ALL: [Layer; 5] = [
        Layer::Container,
        Layer::Snappy,
        Layer::Raw,
        Layer::Message,
        Layer::Entity,
    ];

    pub const fn code(self) -> u8 {
        match self {
            Layer::Container => 0,
            Layer::Snappy => 1,
            Layer::Raw => 2,
            Layer::Message => 3,
            Layer::Entity => 4,
        }
    }

    pub fn from_code(code: u8) -> Option<Layer> {
        Layer::ALL.into_iter().find(|layer| layer.code() == code)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Layer::Container => "container",
            Layer::Snappy => "snappy",
            Layer::Raw => "raw",
            Layer::Message => "message",
            Layer::Entity => "entity",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ColumnKey {
    pub layer: Layer,
    pub id: u64,
}

impl fmt::Display for ColumnKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} column {}", self.layer.name(), self.id)
    }
}

impl ColumnKey {
    pub const fn new(layer: Layer, id: u64) -> Self {
        Self { layer, id }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Column {
    Ints(Vec<u64>),
    Bytes(Vec<u8>),
}

impl Column {
    pub fn len(&self) -> usize {
        match self {
            Column::Ints(ints) => ints.len(),
            Column::Bytes(bytes) => bytes.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub const fn kind(&self) -> Kind {
        match self {
            Column::Ints(_) => Kind::Ints,
            Column::Bytes(_) => Kind::Bytes,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ints,
    Bytes,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Columns(pub BTreeMap<ColumnKey, Column>);

#[derive(Debug, Error)]
pub enum SplitError {
    #[error("the {} layer cannot split this input: {reason}", layer.name())]
    Unsupported { layer: Layer, reason: String },
    #[error("{key} already holds {held:?}, cannot append {appended:?}")]
    KindMismatch {
        key: ColumnKey,
        held: Kind,
        appended: Kind,
    },
}

impl SplitError {
    pub fn unsupported(layer: Layer, reason: impl Into<String>) -> Self {
        Self::Unsupported {
            layer,
            reason: reason.into(),
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum JoinError {
    #[error("{0} ends before everything was read from it")]
    Exhausted(ColumnKey),
    #[error("{key} holds {held:?}, not {wanted:?}")]
    WrongKind {
        key: ColumnKey,
        held: Kind,
        wanted: Kind,
    },
    #[error("{0} has data left that nothing read")]
    Unread(ColumnKey),
    #[error("the {} layer cannot rebuild from its columns: {reason}", layer.name())]
    Invalid { layer: Layer, reason: String },
}

impl JoinError {
    pub fn invalid(layer: Layer, reason: impl Into<String>) -> Self {
        Self::Invalid {
            layer,
            reason: reason.into(),
        }
    }
}

impl Columns {
    pub fn push_int(&mut self, key: ColumnKey, value: u64) -> Result<(), SplitError> {
        match self
            .0
            .entry(key)
            .or_insert_with(|| Column::Ints(Vec::new()))
        {
            Column::Ints(ints) => {
                ints.push(value);
                Ok(())
            }
            Column::Bytes(_) => Err(SplitError::KindMismatch {
                key,
                held: Kind::Bytes,
                appended: Kind::Ints,
            }),
        }
    }

    pub fn push_bytes(&mut self, key: ColumnKey, bytes: &[u8]) -> Result<(), SplitError> {
        match self
            .0
            .entry(key)
            .or_insert_with(|| Column::Bytes(Vec::new()))
        {
            Column::Bytes(held) => {
                held.extend_from_slice(bytes);
                Ok(())
            }
            Column::Ints(_) => Err(SplitError::KindMismatch {
                key,
                held: Kind::Ints,
                appended: Kind::Bytes,
            }),
        }
    }

    pub fn append(&mut self, more: Columns) -> Result<(), SplitError> {
        for (key, column) in more.0 {
            match (self.0.get_mut(&key), column) {
                (None, column) => {
                    self.0.insert(key, column);
                }
                (Some(Column::Ints(held)), Column::Ints(mut ints)) => held.append(&mut ints),
                (Some(Column::Bytes(held)), Column::Bytes(mut bytes)) => held.append(&mut bytes),
                (Some(held), column) => {
                    return Err(SplitError::KindMismatch {
                        key,
                        held: held.kind(),
                        appended: column.kind(),
                    });
                }
            }
        }
        Ok(())
    }

    pub fn of_layer(&self, layer: Layer) -> impl Iterator<Item = (&ColumnKey, &Column)> {
        self.0.iter().filter(move |(key, _)| key.layer == layer)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntLayout {
    Varint,
    Fixed(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntBytes {
    layout: IntLayout,
    bytes: Vec<u8>,
    count: usize,
    largest: u64,
}

impl Default for IntBytes {
    fn default() -> Self {
        Self {
            layout: IntLayout::Varint,
            bytes: Vec::new(),
            count: 0,
            largest: 0,
        }
    }
}

impl IntBytes {
    pub fn from_bytes(layout: IntLayout, bytes: Vec<u8>) -> Option<Self> {
        if let IntLayout::Fixed(width) = layout
            && (!matches!(width, 1 | 2 | 4 | 8) || !bytes.len().is_multiple_of(width))
        {
            return None;
        }
        let mut ints = Self {
            layout,
            bytes,
            count: 0,
            largest: 0,
        };
        let mut at = 0;
        while at < ints.bytes.len() {
            let (value, next) = match layout {
                IntLayout::Varint => {
                    let mut next = at;
                    (varint::read(&ints.bytes, &mut next)?, next)
                }
                IntLayout::Fixed(_) => ints.read_at(at)?,
            };
            ints.count += 1;
            ints.largest = ints.largest.max(value);
            at = next;
        }
        Some(ints)
    }

    pub fn push(&mut self, value: u64) {
        self.convert_to_varints();
        varint::write(&mut self.bytes, value);
        self.count += 1;
        self.largest = self.largest.max(value);
    }

    #[inline]
    fn convert_to_varints(&mut self) {
        if self.layout == IntLayout::Varint {
            return;
        }
        let mut varints = Vec::new();
        self.iter()
            .for_each(|value| varint::write(&mut varints, value));
        self.bytes = varints;
        self.layout = IntLayout::Varint;
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn largest(&self) -> u64 {
        self.largest
    }

    pub fn layout(&self) -> IntLayout {
        self.layout
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[inline]
    pub fn read_at(&self, at: usize) -> Option<(u64, usize)> {
        read_int(&self.bytes, self.layout, at)
    }

    pub fn iter(&self) -> IntBytesIter<'_> {
        IntBytesIter {
            bytes: &self.bytes,
            layout: self.layout,
            at: 0,
            left: self.count,
        }
    }
}

pub struct IntBytesIter<'a> {
    bytes: &'a [u8],
    layout: IntLayout,
    at: usize,
    left: usize,
}

impl Iterator for IntBytesIter<'_> {
    type Item = u64;

    #[inline]
    fn next(&mut self) -> Option<u64> {
        let (value, next) = read_int(self.bytes, self.layout, self.at)?;
        self.at = next;
        self.left = self.left.saturating_sub(1);
        Some(value)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left, Some(self.left))
    }
}

#[inline]
fn read_int(bytes: &[u8], layout: IntLayout, at: usize) -> Option<(u64, usize)> {
    match layout {
        IntLayout::Varint => match bytes.get(at..)? {
            [byte, ..] if *byte < 0x80 => Some((u64::from(*byte), at + 1)),
            rest => read_long_varint(rest, at),
        },
        IntLayout::Fixed(width) => {
            let end = at.checked_add(width)?;
            let mut le = [0u8; 8];
            le.get_mut(..width)?.copy_from_slice(bytes.get(at..end)?);
            Some((u64::from_le_bytes(le), end))
        }
    }
}

fn read_long_varint(rest: &[u8], at: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for (i, &byte) in rest.iter().enumerate() {
        let shift = u32::try_from(i * 7).ok()?;
        value |= u64::from(byte & 0x7f).checked_shl(shift)?;
        if byte < 0x80 {
            return Some((value, at + i + 1));
        }
    }
    None
}

impl Extend<u64> for IntBytes {
    fn extend<T: IntoIterator<Item = u64>>(&mut self, values: T) {
        values.into_iter().for_each(|value| self.push(value));
    }
}

impl FromIterator<u64> for IntBytes {
    fn from_iter<T: IntoIterator<Item = u64>>(values: T) -> Self {
        let mut ints = Self::default();
        ints.extend(values);
        ints
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stored {
    Ints(IntBytes),
    Bytes(Vec<u8>),
}

impl Stored {
    pub fn len(&self) -> usize {
        match self {
            Stored::Ints(ints) => ints.len(),
            Stored::Bytes(bytes) => bytes.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub const fn kind(&self) -> Kind {
        match self {
            Stored::Ints(_) => Kind::Ints,
            Stored::Bytes(_) => Kind::Bytes,
        }
    }
}

impl From<Column> for Stored {
    fn from(column: Column) -> Self {
        match column {
            Column::Ints(ints) => Stored::Ints(ints.into_iter().collect()),
            Column::Bytes(bytes) => Stored::Bytes(bytes),
        }
    }
}

impl From<&Stored> for Column {
    fn from(stored: &Stored) -> Self {
        match stored {
            Stored::Ints(ints) => Column::Ints(ints.iter().collect()),
            Stored::Bytes(bytes) => Column::Bytes(bytes.to_vec()),
        }
    }
}

#[derive(Default)]
pub struct ColumnStore {
    position_by_key: FxHashMap<ColumnKey, u32>,
    columns: Vec<(ColumnKey, Stored)>,
    checkpoint: Option<Checkpoint>,
}

#[derive(Default)]
struct Checkpoint {
    active: bool,
    columns_before: usize,
    lengths_before_first_touch: Vec<(u32, Length)>,
    generation: u64,
    touched_in_generation: Vec<u64>,
    kind_conflicts: Vec<KindConflict>,
    discarded_ints: IntBytes,
    discarded_bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
struct KindConflict {
    key: ColumnKey,
    written: Kind,
    held: Kind,
}

#[derive(Clone, Copy)]
enum Length {
    Ints {
        bytes: usize,
        count: usize,
        largest: u64,
    },
    Bytes(usize),
}

impl Checkpoint {
    fn forget(&mut self) {
        self.active = false;
        self.columns_before = 0;
        self.lengths_before_first_touch.clear();
        self.kind_conflicts.clear();
        self.discarded_ints = IntBytes::default();
        self.discarded_bytes.clear();
    }

    fn remember(&mut self, at: u32, stored: &mut Stored) {
        let i = at as usize;
        if i >= self.columns_before {
            return;
        }
        if self.touched_in_generation.len() < self.columns_before {
            self.touched_in_generation.resize(self.columns_before, 0);
        }
        if self.touched_in_generation[i] == self.generation {
            return;
        }
        self.touched_in_generation[i] = self.generation;
        let length = match stored {
            Stored::Ints(ints) => {
                ints.convert_to_varints();
                Length::Ints {
                    bytes: ints.bytes.len(),
                    count: ints.count,
                    largest: ints.largest,
                }
            }
            Stored::Bytes(bytes) => Length::Bytes(bytes.len()),
        };
        self.lengths_before_first_touch.push((at, length));
    }
}

impl ColumnStore {
    fn position(&mut self, key: ColumnKey, empty: impl FnOnce() -> Stored) -> u32 {
        match self.position_by_key.get(&key) {
            Some(&at) => at,
            None => {
                let at = self.columns.len() as u32;
                self.columns.push((key, empty()));
                self.position_by_key.insert(key, at);
                at
            }
        }
    }

    fn written_aside(
        &mut self,
        key: ColumnKey,
        at: u32,
        written: Kind,
    ) -> Result<bool, SplitError> {
        let Some(checkpoint) = &mut self.checkpoint else {
            return Ok(false);
        };
        if at as usize >= checkpoint.columns_before {
            return Ok(false);
        }
        let earlier = checkpoint.kind_conflicts.iter().find(|c| c.key == key);
        if let Some(conflict) = earlier {
            return match conflict.written == written {
                true => Ok(true),
                false => Err(SplitError::KindMismatch {
                    key,
                    held: conflict.written,
                    appended: written,
                }),
            };
        }
        let held = self.columns[at as usize].1.kind();
        if held == written {
            return Ok(false);
        }
        checkpoint
            .kind_conflicts
            .push(KindConflict { key, written, held });
        Ok(true)
    }

    fn ints_mut(&mut self, key: ColumnKey) -> Result<&mut IntBytes, SplitError> {
        let at = self.position(key, || Stored::Ints(IntBytes::default()));
        let aside = self.written_aside(key, at, Kind::Ints)?;
        let Self {
            columns,
            checkpoint,
            ..
        } = self;
        let stored = &mut columns[at as usize].1;
        match (aside, checkpoint) {
            (true, Some(checkpoint)) => return Ok(&mut checkpoint.discarded_ints),
            (_, Some(checkpoint)) => checkpoint.remember(at, stored),
            (_, None) => {}
        }
        match stored {
            Stored::Ints(ints) => Ok(ints),
            Stored::Bytes(_) => Err(SplitError::KindMismatch {
                key,
                held: Kind::Bytes,
                appended: Kind::Ints,
            }),
        }
    }

    fn bytes_mut(&mut self, key: ColumnKey) -> Result<&mut Vec<u8>, SplitError> {
        let at = self.position(key, || Stored::Bytes(Vec::new()));
        let aside = self.written_aside(key, at, Kind::Bytes)?;
        let Self {
            columns,
            checkpoint,
            ..
        } = self;
        let stored = &mut columns[at as usize].1;
        match (aside, checkpoint) {
            (true, Some(checkpoint)) => return Ok(&mut checkpoint.discarded_bytes),
            (_, Some(checkpoint)) => checkpoint.remember(at, stored),
            (_, None) => {}
        }
        match stored {
            Stored::Bytes(bytes) => Ok(bytes),
            Stored::Ints(_) => Err(SplitError::KindMismatch {
                key,
                held: Kind::Ints,
                appended: Kind::Bytes,
            }),
        }
    }

    pub fn push_int(&mut self, key: ColumnKey, value: u64) -> Result<(), SplitError> {
        self.ints_mut(key)?.push(value);
        Ok(())
    }

    pub fn push_bytes(&mut self, key: ColumnKey, bytes: &[u8]) -> Result<(), SplitError> {
        self.bytes_mut(key)?.extend_from_slice(bytes);
        Ok(())
    }

    pub fn push_ints(&mut self, key: ColumnKey, ints: IntBytes) -> Result<(), SplitError> {
        match self.position_by_key.get(&key) {
            None if ints.is_empty() => Ok(()),
            None => {
                self.position(key, || Stored::Ints(ints));
                Ok(())
            }
            Some(_) => {
                self.ints_mut(key)?.extend(ints.iter());
                Ok(())
            }
        }
    }

    pub fn append(&mut self, more: Columns) -> Result<(), SplitError> {
        for (key, column) in more.0 {
            match column {
                Column::Ints(ints) => self.ints_mut(key)?.extend(ints),
                Column::Bytes(bytes) => match self.position_by_key.get(&key) {
                    None => {
                        self.position(key, || Stored::Bytes(bytes));
                    }
                    Some(_) => self.bytes_mut(key)?.extend_from_slice(&bytes),
                },
            }
        }
        Ok(())
    }

    pub fn checkpoint(&mut self) {
        let mut checkpoint = self.checkpoint.take().unwrap_or_default();
        checkpoint.forget();
        checkpoint.active = true;
        checkpoint.columns_before = self.columns.len();
        checkpoint.generation += 1;
        self.checkpoint = Some(checkpoint);
    }

    pub fn commit(&mut self) -> Result<(), SplitError> {
        let Some(checkpoint) = &mut self.checkpoint else {
            return Ok(());
        };
        let first_conflict = checkpoint
            .kind_conflicts
            .iter()
            .min_by_key(|conflict| conflict.key)
            .copied();
        checkpoint.forget();
        match first_conflict {
            None => Ok(()),
            Some(KindConflict { key, written, held }) => Err(SplitError::KindMismatch {
                key,
                held,
                appended: written,
            }),
        }
    }

    pub fn roll_back(&mut self) {
        let Some(checkpoint) = self.checkpoint.as_mut().filter(|c| c.active) else {
            return;
        };
        for &(at, length) in &checkpoint.lengths_before_first_touch {
            match (&mut self.columns[at as usize].1, length) {
                (
                    Stored::Ints(ints),
                    Length::Ints {
                        bytes,
                        count,
                        largest,
                    },
                ) => {
                    ints.bytes.truncate(bytes);
                    ints.count = count;
                    ints.largest = largest;
                }
                (Stored::Bytes(held), Length::Bytes(len)) => held.truncate(len),
                _ => {}
            }
        }
        for (key, _) in self.columns.drain(checkpoint.columns_before..) {
            self.position_by_key.remove(&key);
        }
        checkpoint.forget();
    }

    pub fn get(&self, key: &ColumnKey) -> Option<&Stored> {
        self.position_by_key
            .get(key)
            .map(|&at| &self.columns[at as usize].1)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&ColumnKey, &Stored)> {
        let mut in_key_order: Vec<&(ColumnKey, Stored)> = self.columns.iter().collect();
        in_key_order.sort_unstable_by_key(|(key, _)| *key);
        in_key_order.into_iter().map(|(key, stored)| (key, stored))
    }

    fn keys(&self) -> impl Iterator<Item = ColumnKey> + '_ {
        self.columns.iter().map(|(key, _)| *key)
    }
}

impl PartialEq for ColumnStore {
    fn eq(&self, other: &Self) -> bool {
        self.columns.len() == other.columns.len() && self.iter().eq(other.iter())
    }
}

impl Eq for ColumnStore {}

impl fmt::Debug for ColumnStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl FromIterator<(ColumnKey, Stored)> for ColumnStore {
    fn from_iter<T: IntoIterator<Item = (ColumnKey, Stored)>>(columns: T) -> Self {
        let mut store = Self::default();
        for (key, stored) in columns {
            match store.position_by_key.get(&key) {
                Some(&at) => store.columns[at as usize].1 = stored,
                None => {
                    store.position(key, || stored);
                }
            }
        }
        store
    }
}

impl From<Columns> for ColumnStore {
    fn from(columns: Columns) -> Self {
        columns
            .0
            .into_iter()
            .map(|(key, column)| (key, Stored::from(column)))
            .collect()
    }
}

impl From<&ColumnStore> for Columns {
    fn from(store: &ColumnStore) -> Self {
        Columns(
            store
                .iter()
                .map(|(&key, stored)| (key, Column::from(stored)))
                .collect(),
        )
    }
}

pub trait ColumnWriter {
    fn push_int(&mut self, key: ColumnKey, value: u64) -> Result<(), SplitError>;
    fn push_bytes(&mut self, key: ColumnKey, bytes: &[u8]) -> Result<(), SplitError>;
    fn push_ints(&mut self, key: ColumnKey, ints: IntBytes) -> Result<(), SplitError> {
        ints.iter().try_for_each(|value| self.push_int(key, value))
    }
    fn append_columns(&mut self, more: Columns) -> Result<(), SplitError>;
}

impl ColumnWriter for Columns {
    fn push_int(&mut self, key: ColumnKey, value: u64) -> Result<(), SplitError> {
        Columns::push_int(self, key, value)
    }

    fn push_bytes(&mut self, key: ColumnKey, bytes: &[u8]) -> Result<(), SplitError> {
        Columns::push_bytes(self, key, bytes)
    }

    fn append_columns(&mut self, more: Columns) -> Result<(), SplitError> {
        Columns::append(self, more)
    }
}

impl ColumnWriter for ColumnStore {
    fn push_int(&mut self, key: ColumnKey, value: u64) -> Result<(), SplitError> {
        ColumnStore::push_int(self, key, value)
    }

    fn push_bytes(&mut self, key: ColumnKey, bytes: &[u8]) -> Result<(), SplitError> {
        ColumnStore::push_bytes(self, key, bytes)
    }

    fn push_ints(&mut self, key: ColumnKey, ints: IntBytes) -> Result<(), SplitError> {
        ColumnStore::push_ints(self, key, ints)
    }

    fn append_columns(&mut self, more: Columns) -> Result<(), SplitError> {
        ColumnStore::append(self, more)
    }
}

pub struct ColumnReader<'a> {
    source: Source<'a>,
    cursors: Vec<Cursor<'a>>,
    cursor_by_key: FxHashMap<ColumnKey, u32>,
    last_read: Option<(ColumnKey, u32)>,
}

struct Cursor<'a> {
    view: Option<View<'a>>,
    at: usize,
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Plain(&'a Columns),
    Stored(&'a ColumnStore),
}

#[derive(Clone, Copy)]
enum View<'a> {
    Ints(&'a [u64]),
    IntBytes(&'a IntBytes),
    Bytes(&'a [u8]),
}

impl<'a> Source<'a> {
    fn view(self, key: ColumnKey) -> Option<View<'a>> {
        match self {
            Source::Plain(columns) => columns.0.get(&key).map(|column| match column {
                Column::Ints(ints) => View::Ints(ints),
                Column::Bytes(bytes) => View::Bytes(bytes),
            }),
            Source::Stored(store) => store.get(&key).map(|stored| match stored {
                Stored::Ints(ints) => View::IntBytes(ints),
                Stored::Bytes(bytes) => View::Bytes(bytes),
            }),
        }
    }

    fn keys(self) -> Vec<ColumnKey> {
        match self {
            Source::Plain(columns) => columns.0.keys().copied().collect(),
            Source::Stored(store) => {
                let mut keys: Vec<ColumnKey> = store.keys().collect();
                keys.sort_unstable();
                keys
            }
        }
    }
}

impl View<'_> {
    fn end(self) -> usize {
        match self {
            View::Ints(ints) => ints.len(),
            View::IntBytes(ints) => ints.as_bytes().len(),
            View::Bytes(bytes) => bytes.len(),
        }
    }

    fn kind(self) -> Kind {
        match self {
            View::Ints(_) | View::IntBytes(_) => Kind::Ints,
            View::Bytes(_) => Kind::Bytes,
        }
    }
}

impl<'a> ColumnReader<'a> {
    pub fn new(columns: &'a Columns) -> Self {
        Self {
            source: Source::Plain(columns),
            cursors: Vec::new(),
            cursor_by_key: FxHashMap::default(),
            last_read: None,
        }
    }

    pub fn stored(store: &'a ColumnStore) -> Self {
        Self {
            source: Source::Stored(store),
            cursors: Vec::new(),
            cursor_by_key: FxHashMap::default(),
            last_read: None,
        }
    }

    #[inline]
    fn cursor(&mut self, key: ColumnKey) -> &mut Cursor<'a> {
        let at = match self.last_read {
            Some((last, at)) if last == key => at,
            _ => {
                let at = match self.cursor_by_key.get(&key) {
                    Some(&at) => at,
                    None => {
                        let at = self.cursors.len() as u32;
                        self.cursors.push(Cursor {
                            view: self.source.view(key),
                            at: 0,
                        });
                        self.cursor_by_key.insert(key, at);
                        at
                    }
                };
                self.last_read = Some((key, at));
                at
            }
        };
        &mut self.cursors[at as usize]
    }

    #[inline]
    pub fn int(&mut self, key: ColumnKey) -> Result<u64, JoinError> {
        let cursor = self.cursor(key);
        let (value, next) = match cursor.view.ok_or(JoinError::Exhausted(key))? {
            View::Ints(ints) => (
                *ints.get(cursor.at).ok_or(JoinError::Exhausted(key))?,
                cursor.at + 1,
            ),
            View::IntBytes(ints) => ints.read_at(cursor.at).ok_or(JoinError::Exhausted(key))?,
            View::Bytes(_) => {
                return Err(JoinError::WrongKind {
                    key,
                    held: Kind::Bytes,
                    wanted: Kind::Ints,
                });
            }
        };
        cursor.at = next;
        Ok(value)
    }

    pub fn count(&mut self, key: ColumnKey) -> Result<usize, JoinError> {
        usize::try_from(self.int(key)?).map_err(|_| JoinError::Exhausted(key))
    }

    pub fn bytes(&mut self, key: ColumnKey, n: usize) -> Result<&'a [u8], JoinError> {
        let cursor = self.cursor(key);
        let held: &'a [u8] = match cursor.view {
            Some(View::Bytes(bytes)) => bytes,
            Some(view) => {
                return Err(JoinError::WrongKind {
                    key,
                    held: view.kind(),
                    wanted: Kind::Bytes,
                });
            }
            None => &[],
        };
        if n == 0 {
            return Ok(&[]);
        }
        let end = cursor.at.checked_add(n).ok_or(JoinError::Exhausted(key))?;
        let bytes = held.get(cursor.at..end).ok_or(JoinError::Exhausted(key))?;
        cursor.at = end;
        Ok(bytes)
    }

    pub fn rest(&mut self, key: ColumnKey) -> Result<&'a [u8], JoinError> {
        let cursor = self.cursor(key);
        let left = cursor.view.map_or(0, View::end).saturating_sub(cursor.at);
        self.bytes(key, left)
    }

    pub fn is_at_end(&self, key: ColumnKey) -> bool {
        match self
            .cursor_by_key
            .get(&key)
            .map(|&at| &self.cursors[at as usize])
        {
            Some(cursor) => cursor.at == cursor.view.map_or(0, View::end),
            None => self.source.view(key).map_or(0, View::end) == 0,
        }
    }

    pub fn finish(self) -> Result<(), JoinError> {
        match self
            .source
            .keys()
            .into_iter()
            .find(|&key| !self.is_at_end(key))
        {
            Some(key) => Err(JoinError::Unread(key)),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTS: ColumnKey = ColumnKey::new(Layer::Container, 1);
    const BYTES: ColumnKey = ColumnKey::new(Layer::Raw, 0);
    const ABSENT: ColumnKey = ColumnKey::new(Layer::Entity, 99);

    fn sample() -> Columns {
        let mut columns = Columns::default();
        columns.push_int(INTS, 7).unwrap();
        columns.push_int(INTS, u64::MAX).unwrap();
        columns.push_bytes(BYTES, b"abc").unwrap();
        columns.push_bytes(BYTES, b"de").unwrap();
        columns
    }

    #[test]
    fn reads_back_in_order_what_was_written() {
        let columns = sample();
        let mut reader = ColumnReader::new(&columns);
        assert_eq!(reader.bytes(BYTES, 2), Ok(&b"ab"[..]));
        assert_eq!(reader.int(INTS), Ok(7));
        assert!(!reader.is_at_end(INTS));
        assert_eq!(reader.int(INTS), Ok(u64::MAX));
        assert_eq!(reader.bytes(BYTES, 1), Ok(&b"c"[..]));
        assert_eq!(reader.rest(BYTES), Ok(&b"de"[..]));
        assert_eq!(reader.rest(BYTES), Ok(&b""[..]));
        assert_eq!(reader.bytes(ABSENT, 0), Ok(&b""[..]));
        assert_eq!(reader.rest(ABSENT), Ok(&b""[..]));
        assert_eq!(reader.finish(), Ok(()));
    }

    #[test]
    fn running_out_and_leaving_data_are_named_errors_and_a_failed_read_takes_nothing() {
        let columns = sample();
        let mut reader = ColumnReader::new(&columns);
        assert_eq!(reader.bytes(BYTES, 6), Err(JoinError::Exhausted(BYTES)));
        assert_eq!(reader.int(ABSENT), Err(JoinError::Exhausted(ABSENT)));
        assert_eq!(reader.bytes(ABSENT, 1), Err(JoinError::Exhausted(ABSENT)));
        assert_eq!(reader.int(INTS), Ok(7));
        assert_eq!(reader.int(INTS), Ok(u64::MAX));
        assert_eq!(reader.int(INTS), Err(JoinError::Exhausted(INTS)));
        assert_eq!(reader.finish(), Err(JoinError::Unread(BYTES)));
    }

    #[test]
    fn kinds_do_not_mix() {
        let mut columns = sample();
        assert!(matches!(
            columns.push_bytes(INTS, b"x"),
            Err(SplitError::KindMismatch { key: INTS, .. })
        ));
        assert!(matches!(
            columns.push_int(BYTES, 1),
            Err(SplitError::KindMismatch { key: BYTES, .. })
        ));
        let mut reader = ColumnReader::new(&columns);
        assert!(matches!(
            reader.int(BYTES),
            Err(JoinError::WrongKind { key: BYTES, .. })
        ));
        assert!(matches!(
            reader.bytes(INTS, 1),
            Err(JoinError::WrongKind { key: INTS, .. })
        ));
    }

    #[test]
    fn append_extends_matching_columns_and_adds_new_ones() {
        let mut columns = sample();
        let mut more = Columns::default();
        more.push_int(INTS, 9).unwrap();
        more.push_bytes(ABSENT, b"new").unwrap();
        columns.append(more).unwrap();
        assert_eq!(columns.0[&INTS], Column::Ints(vec![7, u64::MAX, 9]));
        assert_eq!(columns.0[&ABSENT], Column::Bytes(b"new".to_vec()));

        let mut wrong = Columns::default();
        wrong.push_bytes(INTS, b"x").unwrap();
        assert!(matches!(
            columns.append(wrong),
            Err(SplitError::KindMismatch { key: INTS, .. })
        ));
    }

    #[test]
    fn int_bytes_hold_edge_values_as_the_bytes_of_varint_write() {
        let values = [
            0,
            1,
            0x7f,
            0x80,
            0xff,
            0x100,
            0x3fff,
            0x4000,
            u64::from(u32::MAX),
            u64::MAX - 1,
            u64::MAX,
        ];
        let ints: IntBytes = values.into_iter().collect();
        assert_eq!(ints.len(), values.len());
        assert_eq!(ints.largest(), u64::MAX);
        assert_eq!(ints.layout(), IntLayout::Varint);
        assert!(ints.iter().eq(values));
        let mut expected = Vec::new();
        values
            .iter()
            .for_each(|&value| varint::write(&mut expected, value));
        assert_eq!(ints.as_bytes(), &expected[..]);
        assert_eq!(
            IntBytes::from_bytes(IntLayout::Varint, expected),
            Some(ints)
        );
    }

    #[test]
    fn empty_int_bytes() {
        let ints = IntBytes::default();
        assert!(ints.is_empty());
        assert_eq!((ints.len(), ints.largest()), (0, 0));
        assert_eq!(ints.iter().next(), None);
        assert_eq!(ints.read_at(0), None);
        for layout in [IntLayout::Varint, IntLayout::Fixed(1), IntLayout::Fixed(8)] {
            let empty = IntBytes::from_bytes(layout, Vec::new()).unwrap();
            assert!(empty.is_empty());
        }
    }

    #[test]
    fn int_bytes_of_every_fixed_width() {
        let cases: [(usize, &[u8], &[u64]); 4] = [
            (1, &[2, 1], &[2, 1]),
            (2, &[2, 1, 0xff, 0xff], &[0x102, 0xffff]),
            (4, &[2, 1, 0, 0], &[0x102]),
            (8, &[0xff; 16], &[u64::MAX, u64::MAX]),
        ];
        for (width, bytes, values) in cases {
            let ints = IntBytes::from_bytes(IntLayout::Fixed(width), bytes.to_vec()).unwrap();
            assert!(ints.iter().eq(values.iter().copied()), "width {width}");
            assert_eq!(ints.largest(), values.iter().copied().max().unwrap());
        }
    }

    #[test]
    fn appending_to_a_fixed_layout_rewrites_it_as_varints() {
        let mut mixed = IntBytes::from_bytes(IntLayout::Fixed(2), vec![2, 1, 0, 0]).unwrap();
        mixed.push(u64::MAX);
        mixed.push(5);
        assert_eq!(mixed.layout(), IntLayout::Varint);
        assert!(mixed.iter().eq([0x102, 0, u64::MAX, 5]));
        assert_eq!(mixed.len(), 4);
    }

    #[test]
    fn badly_laid_out_int_bytes_are_refused() {
        assert_eq!(IntBytes::from_bytes(IntLayout::Varint, vec![0x80]), None);
        assert_eq!(
            IntBytes::from_bytes(IntLayout::Varint, vec![0x81, 0x00]),
            None
        );
        assert_eq!(
            IntBytes::from_bytes(IntLayout::Fixed(2), vec![1, 2, 3]),
            None
        );
        assert_eq!(
            IntBytes::from_bytes(IntLayout::Fixed(3), vec![1, 2, 3]),
            None
        );
    }

    #[test]
    fn a_store_reads_like_the_plain_columns_it_was_built_from() {
        let plain = sample();
        let mut store = ColumnStore::default();
        store.push_int(INTS, 7).unwrap();
        store.append(Columns::default()).unwrap();
        let mut rest = Columns::default();
        rest.push_int(INTS, u64::MAX).unwrap();
        rest.push_bytes(BYTES, b"abc").unwrap();
        store.append(rest).unwrap();
        store.push_bytes(BYTES, b"de").unwrap();
        assert_eq!(Columns::from(&store), plain);
        assert_eq!(ColumnStore::from(sample()), store);

        let mut reader = ColumnReader::stored(&store);
        assert_eq!(reader.bytes(BYTES, 2), Ok(&b"ab"[..]));
        assert_eq!(reader.int(INTS), Ok(7));
        assert!(!reader.is_at_end(INTS));
        assert_eq!(reader.int(INTS), Ok(u64::MAX));
        assert!(reader.is_at_end(INTS));
        assert_eq!(reader.int(INTS), Err(JoinError::Exhausted(INTS)));
        assert!(matches!(
            reader.int(BYTES),
            Err(JoinError::WrongKind { key: BYTES, .. })
        ));
        assert!(matches!(
            reader.bytes(INTS, 1),
            Err(JoinError::WrongKind { key: INTS, .. })
        ));
        assert_eq!(reader.bytes(BYTES, 9), Err(JoinError::Exhausted(BYTES)));
        assert_eq!(reader.rest(BYTES), Ok(&b"cde"[..]));
        assert_eq!(reader.rest(ABSENT), Ok(&b""[..]));
        assert_eq!(reader.int(ABSENT), Err(JoinError::Exhausted(ABSENT)));
        assert_eq!(reader.finish(), Ok(()));

        let mut unread = ColumnReader::stored(&store);
        assert_eq!(unread.int(INTS), Ok(7));
        assert_eq!(unread.finish(), Err(JoinError::Unread(INTS)));
    }

    #[test]
    fn a_store_keeps_kinds_apart() {
        let mut store = ColumnStore::from(sample());
        assert!(matches!(
            store.push_bytes(INTS, b"x"),
            Err(SplitError::KindMismatch { key: INTS, .. })
        ));
        assert!(matches!(
            store.push_int(BYTES, 1),
            Err(SplitError::KindMismatch { key: BYTES, .. })
        ));
        let mut wrong = Columns::default();
        wrong.push_int(BYTES, 1).unwrap();
        assert!(matches!(
            store.append(wrong),
            Err(SplitError::KindMismatch { key: BYTES, .. })
        ));
        let mut wrong = Columns::default();
        wrong.push_bytes(INTS, b"").unwrap();
        assert!(matches!(
            store.append(wrong),
            Err(SplitError::KindMismatch { key: INTS, .. })
        ));
    }

    #[test]
    fn an_empty_column_appended_to_a_store_still_exists() {
        let mut store = ColumnStore::from(sample());
        let mut empty = Columns::default();
        empty.push_bytes(ABSENT, b"").unwrap();
        store.append(empty).unwrap();
        assert_eq!(store.get(&ABSENT), Some(&Stored::Bytes(Vec::new())));
    }

    #[test]
    fn ints_pushed_at_once_are_stored_as_if_pushed_one_by_one() {
        let values = [3, 0, u64::MAX, 300];
        let at_once: IntBytes = values.into_iter().collect();
        let mut one_by_one = ColumnStore::from(sample());
        let mut together = ColumnStore::from(sample());
        let mut plain = sample();
        for key in [INTS, ABSENT] {
            for value in values {
                one_by_one.push_int(key, value).unwrap();
            }
            ColumnWriter::push_ints(&mut together, key, at_once.clone()).unwrap();
            ColumnWriter::push_ints(&mut plain, key, at_once.clone()).unwrap();
        }
        assert_eq!(together, one_by_one);
        assert_eq!(Columns::from(&together), plain);
        together.push_ints(BYTES, IntBytes::default()).unwrap_err();
        let nothing = ColumnKey::new(Layer::Entity, 100);
        together.push_ints(nothing, IntBytes::default()).unwrap();
        assert_eq!(together, one_by_one);
    }

    #[test]
    fn a_store_rolled_back_to_its_checkpoint_is_as_it_was_and_a_commit_keeps_everything() {
        let before = ColumnStore::from(sample());
        let mut store = ColumnStore::from(sample());
        let mut fixed = ColumnStore::from_iter([(
            ABSENT,
            Stored::Ints(IntBytes::from_bytes(IntLayout::Fixed(2), vec![2, 1]).unwrap()),
        )]);
        for (store, before) in [(&mut store, &before), (&mut fixed, &ColumnStore::default())] {
            store.checkpoint();
            store.push_int(INTS, u64::MAX).unwrap();
            store.push_int(INTS, 3).unwrap();
            store.push_bytes(BYTES, b"more").unwrap();
            store.push_int(ABSENT, 1 << 40).unwrap();
            store
                .push_bytes(ColumnKey::new(Layer::Snappy, 4), b"new")
                .unwrap();
            store.roll_back();
            if before.get(&ABSENT).is_none() {
                assert_eq!(
                    store.get(&INTS).map(Stored::len),
                    before.get(&INTS).map(Stored::len)
                );
            }
            assert_eq!(store.get(&ColumnKey::new(Layer::Snappy, 4)), None);
        }
        assert_eq!(store, before);
        assert_eq!(
            fixed.get(&ABSENT).map(Column::from),
            Some(Column::Ints(vec![0x102]))
        );

        let mut kept = ColumnStore::from(sample());
        kept.checkpoint();
        kept.push_int(INTS, 3).unwrap();
        kept.push_bytes(ABSENT, b"new").unwrap();
        kept.commit().unwrap();
        kept.push_int(INTS, 4).unwrap();
        kept.roll_back();
        let mut expected = sample();
        expected.push_int(INTS, 3).unwrap();
        expected.push_bytes(ABSENT, b"new").unwrap();
        expected.push_int(INTS, 4).unwrap();
        assert_eq!(Columns::from(&kept), expected);
    }

    #[test]
    fn a_kind_clash_with_a_column_from_before_the_checkpoint_fails_the_commit_not_the_write() {
        let mut store = ColumnStore::from(sample());
        store.checkpoint();
        store.push_bytes(INTS, b"x").unwrap();
        store.push_bytes(INTS, b"y").unwrap();
        assert!(matches!(
            store.push_int(INTS, 1),
            Err(SplitError::KindMismatch {
                key: INTS,
                held: Kind::Bytes,
                appended: Kind::Ints
            })
        ));
        store.push_int(BYTES, 1).unwrap();
        assert!(matches!(
            store.commit(),
            Err(SplitError::KindMismatch {
                key: INTS,
                held: Kind::Ints,
                appended: Kind::Bytes
            })
        ));

        let mut refused = ColumnStore::from(sample());
        refused.checkpoint();
        refused.push_bytes(INTS, b"x").unwrap();
        refused.roll_back();
        refused.checkpoint();
        refused.commit().unwrap();
        assert_eq!(refused, ColumnStore::from(sample()));
    }

    #[test]
    fn layer_codes_round_trip() {
        for layer in Layer::ALL {
            assert_eq!(Layer::from_code(layer.code()), Some(layer));
        }
        assert_eq!(Layer::from_code(5), None);
    }
}

//! remcoder measurement hooks (local addition, not upstream).
//!
//! A thread-local observer sees the exact bit range of every field-path list
//! and every field value the entity decoder consumes. Entity index -1 marks an
//! instance-baseline decode. The remaining hooks cover everything else in
//! `entity_data`: the per-entity header (index delta and 2-bit command), the
//! create payload, and each field-path operation.
use std::cell::RefCell;

use crate::entity::field_path::FieldPath;
use crate::entity::{Serializer, SerializerField};

pub trait Probe {
    fn paths(&mut self, ent: i32, class_id: i32, class: &str, paths: &[FieldPath], data: &[u8], start: usize, end: usize);
    #[allow(clippy::too_many_arguments)]
    fn field(&mut self, ent: i32, class_id: i32, key: u64, serializer: &Serializer, field: &SerializerField, data: &[u8], start: usize, end: usize);
    /// Start of one `CSVCMsg_PacketEntities` with `updates` entity headers.
    fn message(&mut self, _updates: usize, _data: &[u8]) {}
    /// Entity header: `[start, end)` holds the index delta and the command.
    fn header(&mut self, _ent: i32, _cmd: u8, _data: &[u8], _start: usize, _end: usize) {}
    /// Create payload (class id, serial, trailing varint) in `[start, end)`.
    #[allow(clippy::too_many_arguments)]
    fn create(&mut self, _ent: i32, _class_id: i32, _serial: u32, _extra: u32, _data: &[u8], _start: usize, _end: usize) {}
    /// One field-path operation taking `prev` to `next` (`None` = finish).
    fn path_op(&mut self, _prev: &FieldPath, _next: Option<&FieldPath>, _data: &[u8], _start: usize, _end: usize) {}
    /// End of the message; `pos` is the bit position after the last update.
    fn message_end(&mut self, _data: &[u8], _pos: usize) {}
}

thread_local! {
    static PROBE: RefCell<Option<Box<dyn Probe>>> = const { RefCell::new(None) };
}

pub fn install(probe: Box<dyn Probe>) {
    PROBE.with(|p| *p.borrow_mut() = Some(probe));
}

pub fn take() -> Option<Box<dyn Probe>> {
    PROBE.with(|p| p.borrow_mut().take())
}

#[inline]
pub(crate) fn paths(ent: i32, class_id: i32, class: &str, paths: &[FieldPath], data: &[u8], start: usize, end: usize) {
    PROBE.with(|p| {
        if let Some(probe) = p.borrow_mut().as_mut() {
            probe.paths(ent, class_id, class, paths, data, start, end);
        }
    });
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn field(ent: i32, class_id: i32, key: u64, serializer: &Serializer, field: &SerializerField, data: &[u8], start: usize, end: usize) {
    PROBE.with(|p| {
        if let Some(probe) = p.borrow_mut().as_mut() {
            probe.field(ent, class_id, key, serializer, field, data, start, end);
        }
    });
}

macro_rules! forward {
    ($name:ident($($arg:ident: $ty:ty),*)) => {
        #[inline]
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn $name($($arg: $ty),*) {
            PROBE.with(|p| {
                if let Some(probe) = p.borrow_mut().as_mut() {
                    probe.$name($($arg),*);
                }
            });
        }
    };
}

forward!(message(updates: usize, data: &[u8]));
forward!(header(ent: i32, cmd: u8, data: &[u8], start: usize, end: usize));
forward!(create(ent: i32, class_id: i32, serial: u32, extra: u32, data: &[u8], start: usize, end: usize));
forward!(path_op(prev: &FieldPath, next: Option<&FieldPath>, data: &[u8], start: usize, end: usize));
forward!(message_end(data: &[u8], pos: usize));

//! Transitional typed-array element class definitions kept for `vm/jit/compiler.rs`.
//!
//! After the J3-A2 object layout cutover, inline typed-array probing is disabled (`compute` returns
//! `None`) and compiled code delegates to the typed-array fast helpers in `vm/jit/helpers.rs`.

use super::layout::ObjectLayout;
use crate::builtins::typed_array::TypedArrayKind;

/// How compiled code reads and writes an element of one kind: the class says how to load, store
/// and convert it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElementClass {
    Int8 = 1,
    Uint8 = 2,
    Int16 = 3,
    Uint16 = 4,
    Int32 = 5,
    Uint32 = 6,
    Float32 = 7,
    Float64 = 8,
}

impl ElementClass {
    const fn shift(self) -> u8 {
        match self {
            Self::Int8 | Self::Uint8 => 0,
            Self::Int16 | Self::Uint16 => 1,
            Self::Int32 | Self::Uint32 | Self::Float32 => 2,
            Self::Float64 => 3,
        }
    }

    const fn entry(self) -> u8 {
        self as u8 | self.shift() << 4
    }

    pub(crate) const CLASS_MASK: i64 = 15;
    pub(crate) const SHIFT_BITS: i64 = 4;
    pub(crate) const CLAMPED: i64 = 0x80;
}

const KINDS: [(TypedArrayKind, u8); 9] = [
    (TypedArrayKind::Int8, ElementClass::Int8.entry()),
    (TypedArrayKind::Uint8, ElementClass::Uint8.entry()),
    (
        TypedArrayKind::Uint8Clamped,
        ElementClass::Uint8.entry() | ElementClass::CLAMPED as u8,
    ),
    (TypedArrayKind::Int16, ElementClass::Int16.entry()),
    (TypedArrayKind::Uint16, ElementClass::Uint16.entry()),
    (TypedArrayKind::Int32, ElementClass::Int32.entry()),
    (TypedArrayKind::Uint32, ElementClass::Uint32.entry()),
    (TypedArrayKind::Float32, ElementClass::Float32.entry()),
    (TypedArrayKind::Float64, ElementClass::Float64.entry()),
];

/// The entry of each kind, by its discriminant; zero for a kind left to the helpers.
pub(crate) static KIND_CLASSES: [u8; 16] = {
    let mut table = [0; 16];
    let mut index = 0;
    while index < KINDS.len() {
        table[KINDS[index].0 as usize] = KINDS[index].1;
        index += 1;
    }
    table
};

/// Legacy typed-array offset table kept for `vm/jit/compiler.rs` until JIT v2 replaces it.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub(crate) struct TypedLayout {
    pub(crate) vtable: i64,
    pub(crate) buffer_tag: i32,
    pub(crate) buffer: i32,
    pub(crate) length: i32,
    pub(crate) has_length: i32,
    pub(crate) byte_offset: i32,
    pub(crate) kind: i32,
    pub(crate) array_buffer_tag: i64,
    pub(crate) bytes: i32,
    pub(crate) bytes_len: i32,
}

/// Disabled after the J3-A2 object layout cutover; compiled code uses the fast helpers.
#[allow(dead_code)]
pub(crate) const fn compute(_layout: &ObjectLayout) -> Option<TypedLayout> {
    None
}

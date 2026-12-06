//! Zero-GC single-buffer fast path for `JSON.stringify(value)` with no replacer and no spacing.
//!
//! Traverses plain shared-shape objects and dense arrays directly via raw NaN-boxed slot reads,
//! formatting straight into a single Latin-1 (upgrading lazily to UTF-16) buffer. Any value or
//! object that might trigger observable JS behavior (`toJSON`, getters, proxies, boxed primitives,
//! `BigInt`, `RawJson`, non-default prototypes, indexed keys on plain objects, or deep nesting)
//! returns `Ok(None)` so the caller falls back cleanly to the full specification algorithm.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::{CellPtr, RawValue, ValueTag, cell_ptr_from_raw_value};
use boa_jit_abi::ElementsKind;
use boa_string::{JsStr, JsStrVariant};

use crate::{
    Context, JsNativeError, JsResult, JsString, JsValue,
    builtins::number::format_i32_bytes,
    js_string,
    object::{
        cell::{
            cell_array_length, cell_get_inobject_raw, cell_header, cell_is_array, cell_is_ordinary,
            cell_shape,
        },
        elements::Elements,
        protectors::ProtectorKind,
        shape::v2::{PropertyKind, SlotLocation, borrow_descriptors},
        slots::SlotArray,
    },
    property::PropertyKey,
};

/// Maximum recursion depth handled by the fast path before deferring to the slow path.
const MAX_FAST_DEPTH: usize = 128;

/// Lookup table for Latin-1 bytes requiring JSON string escaping (`< 0x20`, `'"'`, `'\\'`).
const NEEDS_ESCAPE_BYTE: [bool; 256] = {
    let mut table = [false; 256];
    let mut i = 0;
    while i < 0x20 {
        table[i] = true;
        i += 1;
    }
    table[b'"' as usize] = true;
    table[b'\\' as usize] = true;
    table
};

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

enum FastError {
    Fallback,
    Cyclic,
}

enum JsonBuf {
    Latin1(Vec<u8>),
    Utf16(Vec<u16>),
}

impl JsonBuf {
    #[inline]
    fn new() -> Self {
        Self::Latin1(Vec::with_capacity(256))
    }

    #[inline]
    fn upgrade_to_utf16(&mut self, extra: usize) -> &mut Vec<u16> {
        if let Self::Latin1(bytes) = self {
            let mut u16s = Vec::with_capacity(bytes.len().saturating_add(extra));
            u16s.extend(bytes.iter().copied().map(u16::from));
            *self = Self::Utf16(u16s);
        }
        match self {
            Self::Utf16(u16s) => u16s,
            Self::Latin1(_) => unreachable!("just upgraded to UTF-16"),
        }
    }

    #[inline]
    fn push_ascii_byte(&mut self, b: u8) {
        match self {
            Self::Latin1(v) => v.push(b),
            Self::Utf16(v) => v.push(u16::from(b)),
        }
    }

    #[inline]
    fn push_ascii_bytes(&mut self, s: &[u8]) {
        match self {
            Self::Latin1(v) => v.extend_from_slice(s),
            Self::Utf16(v) => v.extend(s.iter().copied().map(u16::from)),
        }
    }

    fn write_quoted_str(&mut self, s: JsStr<'_>) {
        match s.variant() {
            JsStrVariant::Latin1(bytes) => match self {
                Self::Latin1(dst) => write_quoted_latin1_to_bytes(dst, bytes),
                Self::Utf16(dst) => write_quoted_latin1_to_u16(dst, bytes),
            },
            JsStrVariant::Utf16(units) => {
                let dst = self.upgrade_to_utf16(units.len() + 2);
                write_quoted_utf16(dst, units);
            }
        }
    }

    fn into_js_string(self) -> JsString {
        match self {
            Self::Latin1(bytes) => JsString::from(JsStr::latin1(&bytes)),
            Self::Utf16(units) => JsString::from(&units[..]),
        }
    }
}

#[inline]
fn write_escape_byte(dst: &mut Vec<u8>, b: u8) {
    match b {
        0x08 => dst.extend_from_slice(br"\b"),
        0x09 => dst.extend_from_slice(br"\t"),
        0x0A => dst.extend_from_slice(br"\n"),
        0x0C => dst.extend_from_slice(br"\f"),
        0x0D => dst.extend_from_slice(br"\r"),
        b'"' => dst.extend_from_slice(br#"\""#),
        b'\\' => dst.extend_from_slice(br"\\"),
        _ => dst.extend_from_slice(&[
            b'\\',
            b'u',
            b'0',
            b'0',
            HEX_LOWER[(b >> 4) as usize],
            HEX_LOWER[(b & 0xF) as usize],
        ]),
    }
}

#[inline]
fn write_escape_u16(dst: &mut Vec<u16>, unit: u16) {
    match unit {
        0x08 => dst.extend_from_slice(&[u16::from(b'\\'), u16::from(b'b')]),
        0x09 => dst.extend_from_slice(&[u16::from(b'\\'), u16::from(b't')]),
        0x0A => dst.extend_from_slice(&[u16::from(b'\\'), u16::from(b'n')]),
        0x0C => dst.extend_from_slice(&[u16::from(b'\\'), u16::from(b'f')]),
        0x0D => dst.extend_from_slice(&[u16::from(b'\\'), u16::from(b'r')]),
        0x22 => dst.extend_from_slice(&[u16::from(b'\\'), u16::from(b'"')]),
        0x5C => dst.extend_from_slice(&[u16::from(b'\\'), u16::from(b'\\')]),
        _ => dst.extend_from_slice(&[
            u16::from(b'\\'),
            u16::from(b'u'),
            u16::from(HEX_LOWER[((unit >> 12) & 0xF) as usize]),
            u16::from(HEX_LOWER[((unit >> 8) & 0xF) as usize]),
            u16::from(HEX_LOWER[((unit >> 4) & 0xF) as usize]),
            u16::from(HEX_LOWER[(unit & 0xF) as usize]),
        ]),
    }
}

#[inline]
fn write_quoted_latin1_to_bytes(dst: &mut Vec<u8>, bytes: &[u8]) {
    dst.reserve(bytes.len() + 2);
    dst.push(b'"');
    let mut chunk_start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if NEEDS_ESCAPE_BYTE[b as usize] {
            if i > chunk_start {
                dst.extend_from_slice(&bytes[chunk_start..i]);
            }
            write_escape_byte(dst, b);
            chunk_start = i + 1;
        }
    }
    if chunk_start < bytes.len() {
        dst.extend_from_slice(&bytes[chunk_start..]);
    }
    dst.push(b'"');
}

fn write_quoted_latin1_to_u16(dst: &mut Vec<u16>, bytes: &[u8]) {
    dst.reserve(bytes.len() + 2);
    dst.push(u16::from(b'"'));
    for &b in bytes {
        if NEEDS_ESCAPE_BYTE[b as usize] {
            write_escape_u16(dst, u16::from(b));
        } else {
            dst.push(u16::from(b));
        }
    }
    dst.push(u16::from(b'"'));
}

fn write_quoted_utf16(dst: &mut Vec<u16>, units: &[u16]) {
    dst.reserve(units.len() + 2);
    dst.push(u16::from(b'"'));
    let mut i = 0;
    let mut chunk_start = 0;
    let len = units.len();
    while i < len {
        let u = units[i];
        if u < 0x20 || u == u16::from(b'"') || u == u16::from(b'\\') {
            if i > chunk_start {
                dst.extend_from_slice(&units[chunk_start..i]);
            }
            write_escape_u16(dst, u);
            i += 1;
            chunk_start = i;
        } else if (0xD800..=0xDFFF).contains(&u) {
            // Leading surrogate paired with trailing surrogate passes through verbatim;
            // unpaired leading/trailing surrogates must be `\uXXXX`-escaped per ECMA-262 25.5.2.2.
            if (0xD800..=0xDBFF).contains(&u)
                && i + 1 < len
                && (0xDC00..=0xDFFF).contains(&units[i + 1])
            {
                i += 2;
            } else {
                if i > chunk_start {
                    dst.extend_from_slice(&units[chunk_start..i]);
                }
                write_escape_u16(dst, u);
                i += 1;
                chunk_start = i;
            }
        } else {
            i += 1;
        }
    }
    if chunk_start < len {
        dst.extend_from_slice(&units[chunk_start..]);
    }
    dst.push(u16::from(b'"'));
}

struct FastSerializer {
    buf: JsonBuf,
    ryu_buf: ryu_js::Buffer,
    stack: Vec<CellPtr>,
    obj_proto: CellPtr,
    array_proto: CellPtr,
    no_elements_intact: bool,
    to_json_key: PropertyKey,
}

impl FastSerializer {
    fn new(context: &Context) -> Option<Self> {
        let obj_proto = context
            .intrinsics()
            .constructors()
            .object()
            .prototype()
            .cell_ptr();
        let array_proto = context
            .intrinsics()
            .constructors()
            .array()
            .prototype()
            .cell_ptr();
        let to_json_key = PropertyKey::String(js_string!("toJSON"));

        // Ensure default prototype chain has no custom `toJSON` and remains unmodified.
        let obj_proto_shape = cell_shape(obj_proto);
        if obj_proto_shape.prototype_ptr().is_some()
            || obj_proto_shape.lookup_slot(&to_json_key).is_some()
        {
            return None;
        }
        let array_proto_shape = cell_shape(array_proto);
        if array_proto_shape.prototype_ptr() != Some(obj_proto)
            || array_proto_shape.lookup_slot(&to_json_key).is_some()
        {
            return None;
        }

        Some(Self {
            buf: JsonBuf::new(),
            ryu_buf: ryu_js::Buffer::new(),
            stack: Vec::with_capacity(16),
            obj_proto,
            array_proto,
            no_elements_intact: context.protectors().is_intact(ProtectorKind::NoElements),
            to_json_key,
        })
    }

    #[inline]
    fn write_raw_value(&mut self, raw: RawValue) -> Result<(), FastError> {
        match raw.tag() {
            ValueTag::Int32 => {
                let n = raw.as_i32().ok_or(FastError::Fallback)?;
                let mut num_buf = [0u8; 12];
                self.buf.push_ascii_bytes(format_i32_bytes(n, &mut num_buf));
                Ok(())
            }
            ValueTag::Float64 => {
                let f = raw.as_f64().ok_or(FastError::Fallback)?;
                if f.is_finite() {
                    self.buf.push_ascii_bytes(self.ryu_buf.format(f).as_bytes());
                } else {
                    self.buf.push_ascii_bytes(b"null");
                }
                Ok(())
            }
            ValueTag::Bool => {
                self.buf
                    .push_ascii_bytes(if raw.as_bool().unwrap_or(false) {
                        b"true"
                    } else {
                        b"false"
                    });
                Ok(())
            }
            ValueTag::Null => {
                self.buf.push_ascii_bytes(b"null");
                Ok(())
            }
            ValueTag::String => {
                let addr = raw.as_pointer_addr().ok_or(FastError::Fallback)?;
                let ptr = std::ptr::NonNull::new(std::ptr::with_exposed_provenance_mut(addr))
                    .ok_or(FastError::Fallback)?;
                // SAFETY: `raw` is a live `STRING_TAG` value read under no-GC.
                let s = unsafe { core::mem::ManuallyDrop::new(JsString::from_raw(ptr)) };
                self.buf.write_quoted_str(s.as_str());
                Ok(())
            }
            ValueTag::Object => {
                let cell = cell_ptr_from_raw_value(raw).ok_or(FastError::Fallback)?;
                self.write_object_cell(cell)
            }
            ValueTag::Undefined | ValueTag::Symbol | ValueTag::BigInt | ValueTag::Hole => {
                Err(FastError::Fallback)
            }
        }
    }

    #[inline]
    fn write_object_cell(&mut self, cell: CellPtr) -> Result<(), FastError> {
        if cell_is_array(cell) {
            return self.write_array(cell);
        }
        if cell_is_ordinary(cell) && !cell_header(cell).is_immutable_proto() {
            return self.write_ordinary_object(cell);
        }
        Err(FastError::Fallback)
    }

    fn write_array(&mut self, cell: CellPtr) -> Result<(), FastError> {
        let shape = cell_shape(cell);
        if shape.prototype_ptr() != Some(self.array_proto)
            || shape.is_dictionary()
            || shape.property_count() != 0
            || shape.elements_kind == ElementsKind::Dictionary
        {
            return Err(FastError::Fallback);
        }
        if self.stack.contains(&cell) {
            return Err(FastError::Cyclic);
        }
        if self.stack.len() >= MAX_FAST_DEPTH {
            return Err(FastError::Fallback);
        }
        self.stack.push(cell);

        let len = cell_array_length(cell);
        self.buf.push_ascii_byte(b'[');
        if len > 0 {
            let elems = Elements::from_raw_value(cell_header(cell).elements_raw());
            let cap = elems.map_or(0, Elements::capacity).min(len);
            if cap < len && !self.no_elements_intact {
                self.stack.pop();
                return Err(FastError::Fallback);
            }
            for k in 0..len {
                if k > 0 {
                    self.buf.push_ascii_byte(b',');
                }
                if k >= cap {
                    self.buf.push_ascii_bytes(b"null");
                    continue;
                }
                let raw = elems.expect("cap > k implies elements exist").get_raw(k);
                match raw.tag() {
                    ValueTag::Hole => {
                        if !self.no_elements_intact {
                            self.stack.pop();
                            return Err(FastError::Fallback);
                        }
                        self.buf.push_ascii_bytes(b"null");
                    }
                    ValueTag::Undefined | ValueTag::Symbol => {
                        self.buf.push_ascii_bytes(b"null");
                    }
                    _ => {
                        if let Err(err) = self.write_raw_value(raw) {
                            self.stack.pop();
                            return Err(err);
                        }
                    }
                }
            }
        }
        self.buf.push_ascii_byte(b']');
        self.stack.pop();
        Ok(())
    }

    fn write_ordinary_object(&mut self, cell: CellPtr) -> Result<(), FastError> {
        let shape = cell_shape(cell);
        if shape.prototype_ptr() != Some(self.obj_proto)
            || shape.is_dictionary()
            || shape.elements_kind != ElementsKind::Empty
        {
            return Err(FastError::Fallback);
        }
        let count = shape.property_count();
        if count == 0 {
            if self.stack.contains(&cell) {
                return Err(FastError::Cyclic);
            }
            self.buf.push_ascii_bytes(b"{}");
            return Ok(());
        }

        let desc_ptr = shape.descriptors_ptr().ok_or(FastError::Fallback)?;
        let entries = borrow_descriptors(desc_ptr).borrow_entries(count);

        // Pre-scan descriptors before mutating output or checking cycles so any own `toJSON`
        // (even non-enumerable) or enumerable string accessor defers to the slow path.
        for entry in &*entries {
            if entry.key == self.to_json_key {
                return Err(FastError::Fallback);
            }
            if entry.details.attributes.enumerable()
                && matches!(entry.key, PropertyKey::String(_))
                && entry.details.kind != PropertyKind::Data
            {
                return Err(FastError::Fallback);
            }
        }

        if self.stack.contains(&cell) {
            return Err(FastError::Cyclic);
        }
        if self.stack.len() >= MAX_FAST_DEPTH {
            return Err(FastError::Fallback);
        }
        self.stack.push(cell);

        let slots = SlotArray::from_raw_value(cell_header(cell).slots_raw());
        self.buf.push_ascii_byte(b'{');
        let mut wrote_any = false;
        for entry in &*entries {
            if !entry.details.attributes.enumerable() {
                continue;
            }
            let PropertyKey::String(ref key) = entry.key else {
                continue;
            };
            let raw = match entry.details.location {
                SlotLocation::InObject(idx) => {
                    let Some(v) = cell_get_inobject_raw(cell, usize::from(idx)) else {
                        self.stack.pop();
                        return Err(FastError::Fallback);
                    };
                    v
                }
                SlotLocation::OutOfObject(idx) => {
                    let Some(sa) = slots else {
                        self.stack.pop();
                        return Err(FastError::Fallback);
                    };
                    sa.get_raw(idx)
                }
            };
            if matches!(raw.tag(), ValueTag::Undefined | ValueTag::Symbol) {
                continue;
            }
            if wrote_any {
                self.buf.push_ascii_byte(b',');
            }
            self.buf.write_quoted_str(key.as_str());
            self.buf.push_ascii_byte(b':');
            if let Err(err) = self.write_raw_value(raw) {
                self.stack.pop();
                return Err(err);
            }
            wrote_any = true;
        }
        self.buf.push_ascii_byte(b'}');
        self.stack.pop();
        Ok(())
    }
}

/// Attempts zero-GC single-buffer serialization for `JSON.stringify(value)` with no replacer
/// and no indent gap. Returns `Ok(Some(js_value))` on success, `Ok(None)` to fall back to the
/// full spec path, or `Err(TypeError)` when a pure-data cycle is detected.
pub(super) fn try_stringify_fast(value: &JsValue, context: &Context) -> JsResult<Option<JsValue>> {
    // Fast primitive top-level shortcuts without constructing `FastSerializer`.
    if value.is_undefined() || value.is_symbol() {
        return Ok(Some(JsValue::undefined()));
    }
    if value.is_null() {
        return Ok(Some(js_string!("null").into()));
    }
    if let Some(b) = value.as_boolean() {
        return Ok(Some(js_string!(if b { "true" } else { "false" }).into()));
    }
    if let Some(s) = value.as_string() {
        let mut buf = JsonBuf::new();
        buf.write_quoted_str(s.as_str());
        return Ok(Some(buf.into_js_string().into()));
    }
    if let Some(i) = value.as_i32() {
        let mut num_buf = [0u8; 12];
        return Ok(Some(
            JsString::from(JsStr::latin1(format_i32_bytes(i, &mut num_buf))).into(),
        ));
    }
    if let Some(f) = value.as_number() {
        if !f.is_finite() {
            return Ok(Some(js_string!("null").into()));
        }
        let mut ryu_buf = ryu_js::Buffer::new();
        return Ok(Some(
            JsString::from(JsStr::latin1(ryu_buf.format(f).as_bytes())).into(),
        ));
    }

    let Some(obj) = value.as_object() else {
        // BigInt falls back so `BigInt.prototype.toJSON` and standard error paths run intact.
        return Ok(None);
    };

    let Some(mut ser) = FastSerializer::new(context) else {
        return Ok(None);
    };

    match ser.write_object_cell(obj.cell_ptr()) {
        Ok(()) => Ok(Some(ser.buf.into_js_string().into())),
        Err(FastError::Fallback) => Ok(None),
        Err(FastError::Cyclic) => Err(JsNativeError::typ()
            .with_message("cyclic object value")
            .into()),
    }
}

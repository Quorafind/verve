use std::{
    fmt::Display,
    path::{Path, PathBuf},
    rc::Rc,
};

use boa_ast::Position;

mod builder;

use boa_heap::Trace;
use boa_string::JsString;
pub use builder::SourceMapBuilder;

use crate::SpannedSourceText;
#[cfg(test)]
mod tests;

/// Source information.
#[derive(Debug, Default, Clone, Trace)]
// SAFETY: Nothing in Inner needs tracing, so this is safe.
#[boa_heap(empty)]
pub struct SourceInfo {
    inner: Rc<Inner>,
}

impl SourceInfo {
    pub fn new(
        source_map: SourceMap,
        function_name: JsString,
        source_text_spanned: SpannedSourceText,
    ) -> Self {
        Self {
            inner: Rc::new(Inner {
                map: source_map,
                function_name,
                text_spanned: source_text_spanned,
            }),
        }
    }

    pub fn map(&self) -> &SourceMap {
        &self.inner.map
    }

    pub fn function_name(&self) -> &JsString {
        &self.inner.function_name
    }

    pub fn text_spanned(&self) -> &SpannedSourceText {
        &self.inner.text_spanned
    }

    /// Whether both are the source info of the same code.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }

    /// Where the shared info is: the same for every copy, and another's only once every copy
    /// is gone.
    pub fn address(&self) -> usize {
        Rc::as_ptr(&self.inner).addr()
    }
}
#[derive(Debug, Default, Clone)]
struct Inner {
    map: SourceMap,
    function_name: JsString,

    text_spanned: SpannedSourceText,
}

/// Bytecode to source code mapping stored in compact delta + zigzag LEB128 form.
///
/// Cold error-stack lookups (`SourceMap::find`) stream-decode without heap allocation while
/// keeping per-function resident memory 4-6x smaller than unpacked `Entry` slices.
#[derive(Debug, Default, Clone)]
pub struct SourceMap {
    count: u32,
    encoded: Box<[u8]>,
    path: SourcePath,
}

impl SourceMap {
    /// Creates a [`SourceMap`] by encoding `entries` into compact delta-varint bytes.
    pub fn new(entries: Box<[Entry]>, path: SourcePath) -> Self {
        let (count, encoded) = encode_entries(entries.iter().copied());
        Self {
            count,
            encoded,
            path,
        }
    }

    /// Creates an empty [`SourceMap`] with zero heap allocation.
    pub fn empty(path: SourcePath) -> Self {
        Self {
            count: 0,
            encoded: Box::default(),
            path,
        }
    }

    /// Wraps pre-validated delta-varint source-map bytes (e.g. from code cache or builder).
    pub(crate) fn from_encoded(count: u32, encoded: Box<[u8]>, path: SourcePath) -> Self {
        Self {
            count,
            encoded,
            path,
        }
    }

    /// Number of encoded source-map entries.
    pub const fn entry_count(&self) -> u32 {
        self.count
    }

    /// Whether the source map contains no entries.
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Raw delta + zigzag LEB128 bytes matching the code-cache wire encoding.
    pub(crate) fn encoded_bytes(&self) -> &[u8] {
        &self.encoded
    }

    /// Decodes all entries (cold path used for bytecode disassembly/display).
    pub fn decode_entries(&self) -> Vec<Entry> {
        let mut out = Vec::with_capacity(self.count as usize);
        let mut cur = 0usize;
        let mut prev_pc: u32 = 0;
        let mut prev_line: i64 = 1;
        let mut prev_col: i64 = 1;
        for _ in 0..self.count {
            let Some((pc, position)) = decode_next_entry(
                &self.encoded,
                &mut cur,
                &mut prev_pc,
                &mut prev_line,
                &mut prev_col,
            ) else {
                break;
            };
            out.push(Entry { pc, position });
        }
        out
    }

    pub fn find(&self, pc: u32) -> Option<Position> {
        if self.count == 0 {
            return None;
        }
        let mut cur = 0usize;
        let mut prev_pc: u32 = 0;
        let mut prev_line: i64 = 1;
        let mut prev_col: i64 = 1;
        let mut matched: Option<Position> = None;
        let mut saw_any = false;
        for _ in 0..self.count {
            let Some((entry_pc, position)) = decode_next_entry(
                &self.encoded,
                &mut cur,
                &mut prev_pc,
                &mut prev_line,
                &mut prev_col,
            ) else {
                break;
            };
            if pc < entry_pc {
                return if saw_any { matched } else { None };
            }
            matched = position;
            saw_any = true;
        }
        matched
    }

    /// Returns the first non-`None` source position recorded in this map without allocating.
    pub fn first_position(&self) -> Option<Position> {
        if self.count == 0 {
            return None;
        }
        let mut cur = 0usize;
        let mut prev_pc: u32 = 0;
        let mut prev_line: i64 = 1;
        let mut prev_col: i64 = 1;
        for _ in 0..self.count {
            let (_, position) = decode_next_entry(
                &self.encoded,
                &mut cur,
                &mut prev_pc,
                &mut prev_line,
                &mut prev_col,
            )?;
            if position.is_some() {
                return position;
            }
        }
        None
    }

    pub fn path(&self) -> &SourcePath {
        &self.path
    }
}

#[inline]
const fn zigzag_encode(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

#[inline]
const fn zigzag_decode(value: u64) -> i64 {
    ((value >> 1) as i64) ^ (-((value & 1) as i64))
}

#[inline]
fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

#[inline]
fn read_varint(bytes: &[u8], cur: &mut usize) -> Option<u64> {
    let mut out = 0u64;
    let mut shift = 0u32;
    while *cur < bytes.len() {
        let byte = bytes[*cur];
        *cur += 1;
        out |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Some(out);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

#[inline]
fn decode_next_entry(
    bytes: &[u8],
    cur: &mut usize,
    prev_pc: &mut u32,
    prev_line: &mut i64,
    prev_col: &mut i64,
) -> Option<(u32, Option<Position>)> {
    let head = read_varint(bytes, cur)?;
    let tag = head & 0b11;
    let delta_pc = u32::try_from(head >> 2).ok()?;
    let pc = prev_pc.checked_add(delta_pc)?;
    *prev_pc = pc;
    let position = match tag {
        0 => None,
        1 => {
            let dc = zigzag_decode(read_varint(bytes, cur)?);
            let col = prev_col.checked_add(dc)?;
            let line_u32 = u32::try_from(*prev_line).ok()?;
            let col_u32 = u32::try_from(col).ok()?;
            if line_u32 == 0 || col_u32 == 0 {
                return None;
            }
            *prev_col = col;
            Some(Position::new(line_u32, col_u32))
        }
        2 => {
            let dl = zigzag_decode(read_varint(bytes, cur)?);
            let dc = zigzag_decode(read_varint(bytes, cur)?);
            let line = prev_line.checked_add(dl)?;
            let col = prev_col.checked_add(dc)?;
            let line_u32 = u32::try_from(line).ok()?;
            let col_u32 = u32::try_from(col).ok()?;
            if line_u32 == 0 || col_u32 == 0 {
                return None;
            }
            *prev_line = line;
            *prev_col = col;
            Some(Position::new(line_u32, col_u32))
        }
        _ => return None,
    };
    Some((pc, position))
}

pub(crate) fn encode_entries(entries: impl IntoIterator<Item = Entry>) -> (u32, Box<[u8]>) {
    let iter = entries.into_iter();
    let (lower, _) = iter.size_hint();
    let mut out = if lower > 0 {
        Vec::with_capacity(lower.saturating_mul(3))
    } else {
        Vec::new()
    };
    let mut count = 0u32;
    let mut prev_pc: u32 = 0;
    let mut prev_line: i64 = 1;
    let mut prev_col: i64 = 1;
    for entry in iter {
        let delta_pc = entry.pc.saturating_sub(prev_pc);
        prev_pc = entry.pc;
        match entry.position {
            None => write_varint(&mut out, u64::from(delta_pc) << 2),
            Some(position) => {
                let line = i64::from(position.line_number());
                let col = i64::from(position.column_number());
                let dl = line - prev_line;
                let dc = col - prev_col;
                if dl == 0 {
                    write_varint(&mut out, (u64::from(delta_pc) << 2) | 1);
                    write_varint(&mut out, zigzag_encode(dc));
                } else {
                    write_varint(&mut out, (u64::from(delta_pc) << 2) | 2);
                    write_varint(&mut out, zigzag_encode(dl));
                    write_varint(&mut out, zigzag_encode(dc));
                }
                prev_line = line;
                prev_col = col;
            }
        }
        count = count.saturating_add(1);
    }
    (count, out.into_boxed_slice())
}

#[cfg(test)]
fn find_entry(entries: &[Entry], pc: u32) -> Option<Position> {
    SourceMap::new(entries.to_vec().into_boxed_slice(), SourcePath::None).find(pc)
}

// TODO: The line number increments slower than column,
//       maybe we can take advantage of this, for memory optimization?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// Represents the start of a bytecode range that falls under the given position.
    ///
    /// The end of the range is the pc of the next entry.
    /// If the entry is the last, the end of the range is [`u32::MAX`].
    pub pc: u32,

    /// Source code [`Position`].
    pub position: Option<Position>,
}

impl Entry {
    pub const fn pc(&self) -> u32 {
        self.pc
    }

    pub const fn position(&self) -> Option<Position> {
        self.position
    }
}

/// The Path and type of [`boa_engine::Source`]. This applies to functions and objects.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum SourcePath {
    /// There was no source associated with this call.
    #[default]
    None,
    /// The source is from an `eval()` call.
    // TODO: Could add more information, like path in which the eval is located.
    Eval,
    /// The source is from a `JSON.parse()` call.
    // TODO: Could add more information, like path in which the JSON.parse is located.
    Json,
    /// The source is from a file or module. This contains the [`Path`] of the
    /// module (e.g. the absolute file path).
    Path(Rc<Path>),
}

impl From<Option<PathBuf>> for SourcePath {
    fn from(value: Option<PathBuf>) -> Self {
        match value {
            None => Self::None,
            Some(path) => Self::Path(path.into()),
        }
    }
}

impl From<Option<Rc<Path>>> for SourcePath {
    fn from(value: Option<Rc<Path>>) -> Self {
        match value {
            None => Self::None,
            Some(path) => Self::Path(path),
        }
    }
}

impl Display for SourcePath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourcePath::None => f.write_str("unknown at "),
            SourcePath::Eval => f.write_str("eval at "),
            SourcePath::Json => f.write_str("json at "),
            SourcePath::Path(path) => write!(f, "{}", path.display()),
        }
    }
}

/// A struct containing information about native source code.
///
/// # Note
///
/// If the `native-backtrace` feature is not enabled the this becomes [zero sized type][zst].
///
/// [zst]: https://doc.rust-lang.org/nomicon/exotic-sizes.html#zero-sized-types-zsts
#[derive(Debug, Clone, Copy)]
pub struct NativeSourceInfo {
    #[cfg(feature = "native-backtrace")]
    inner: &'static std::panic::Location<'static>,

    #[cfg(not(feature = "native-backtrace"))]
    inner: std::marker::PhantomData<()>,
}

impl NativeSourceInfo {
    /// Returns the source location of the caller of this function.
    ///
    /// If that function’s caller is annotated with `#[track_caller]`, then its call
    /// location will be returned, and so on up the stack to the first call within
    /// a non-tracked function body.
    #[inline]
    #[must_use]
    #[cfg_attr(feature = "native-backtrace", track_caller)]
    pub const fn caller() -> Self {
        Self {
            #[cfg(feature = "native-backtrace")]
            inner: std::panic::Location::caller(),

            #[cfg(not(feature = "native-backtrace"))]
            inner: std::marker::PhantomData,
        }
    }

    /// Return a [`std::panic::Location`].
    ///
    /// # Note
    ///
    /// If the `native-backtrace` feature is not enabled, then this always returns [`None`].
    #[inline]
    #[must_use]
    pub const fn as_location(self) -> Option<&'static std::panic::Location<'static>> {
        #[cfg(feature = "native-backtrace")]
        return Some(self.inner);

        #[cfg(not(feature = "native-backtrace"))]
        return None;
    }
}

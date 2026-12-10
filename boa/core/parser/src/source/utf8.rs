use super::ReadChar;
use std::io::{self, Bytes, Read};

/// Input for UTF-8 encoded sources.
#[derive(Debug)]
pub struct UTF8Input<R> {
    input: Bytes<R>,
}

impl<R: Read> UTF8Input<R> {
    /// Creates a new `UTF8Input` from a UTF-8 encoded source.
    pub(crate) fn new(iter: R) -> Self {
        Self {
            #[allow(clippy::unbuffered_bytes)]
            input: iter.bytes(),
        }
    }
}

impl<R: Read> UTF8Input<R> {
    /// Retrieves the next byte
    fn next_byte(&mut self) -> io::Result<Option<u8>> {
        self.input.next().transpose()
    }
}

impl<R: Read> ReadChar for UTF8Input<R> {
    /// Retrieves the next unchecked char in u32 code point.
    fn next_char(&mut self) -> io::Result<Option<u32>> {
        // Decode UTF-8
        let x = match self.next_byte()? {
            Some(b) if b >= 128 => b,         // UTF-8 codepoint
            b => return Ok(b.map(u32::from)), // ASCII or None
        };

        // Multibyte case follows
        // Decode from a byte combination out of: [[[x y] z] w]
        // NOTE: Performance is sensitive to the exact formulation here
        let init = utf8_first_byte(x, 2);
        let y = self.next_byte()?.unwrap_or(0);
        let mut ch = utf8_acc_cont_byte(init, y);
        if x >= 0xE0 {
            // [[x y z] w] case
            // 5th bit in 0xE0 .. 0xEF is always clear, so `init` is still valid
            let z = self.next_byte()?.unwrap_or(0);
            let y_z = utf8_acc_cont_byte(u32::from(y & CONT_MASK), z);
            ch = (init << 12) | y_z;
            if x >= 0xF0 {
                // [x y z w] case
                // use only the lower 3 bits of `init`
                let w = self.next_byte()?.unwrap_or(0);
                ch = ((init & 7) << 18) | utf8_acc_cont_byte(y_z, w);
            }
        }

        Ok(Some(ch))
    }
}

/// Zero-copy UTF-8 input backed directly by an in-memory byte slice.
///
/// Validates UTF-8 once up front so the lexer can scan ASCII runs directly on `&[u8]` without
/// `std::io::Bytes` per-byte overhead or eager UTF-16 `SourceText` materialization.
#[derive(Debug)]
pub struct UTF8SliceInput<'a> {
    bytes: &'a [u8],
    pos: usize,
    full_utf8: Option<&'a str>,
}

impl<'a> UTF8SliceInput<'a> {
    /// Creates a new `UTF8SliceInput` from a byte slice.
    #[inline]
    #[must_use]
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            full_utf8: std::str::from_utf8(bytes).ok(),
        }
    }

    /// Creates a new `UTF8SliceInput` from a validated UTF-8 `&str` without re-validating UTF-8.
    #[inline]
    #[must_use]
    pub const fn from_utf8_str(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
            full_utf8: Some(s),
        }
    }

    #[inline]
    fn next_byte(&mut self) -> Option<u8> {
        let &b = self.bytes.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }
}

impl ReadChar for UTF8SliceInput<'_> {
    #[inline]
    fn next_char(&mut self) -> io::Result<Option<u32>> {
        let Some(x) = self.next_byte() else {
            return Ok(None);
        };
        if x < 128 {
            return Ok(Some(u32::from(x)));
        }

        let init = utf8_first_byte(x, 2);
        let y = self.next_byte().unwrap_or(0);
        let mut ch = utf8_acc_cont_byte(init, y);
        if x >= 0xE0 {
            let z = self.next_byte().unwrap_or(0);
            let y_z = utf8_acc_cont_byte(u32::from(y & CONT_MASK), z);
            ch = (init << 12) | y_z;
            if x >= 0xF0 {
                let w = self.next_byte().unwrap_or(0);
                ch = ((init & 7) << 18) | utf8_acc_cont_byte(y_z, w);
            }
        }
        Ok(Some(ch))
    }

    #[inline]
    fn remaining_utf8_bytes(&self) -> Option<&[u8]> {
        self.full_utf8.is_some().then(|| &self.bytes[self.pos..])
    }

    #[inline]
    fn advance_utf8_bytes(&mut self, n: usize) {
        self.pos += n;
    }

    #[inline]
    fn full_utf8_str(&self) -> Option<&str> {
        self.full_utf8
    }

    #[inline]
    fn utf8_byte_offset(&self) -> usize {
        self.pos
    }

    #[inline]
    fn seek_utf8_byte_offset(&mut self, offset: usize) -> bool {
        if let Some(full) = self.full_utf8
            && offset <= full.len()
            && full.is_char_boundary(offset)
        {
            self.pos = offset;
            true
        } else {
            false
        }
    }
}

/// Mask of the value bits of a continuation byte.
const CONT_MASK: u8 = 0b0011_1111;

/// Returns the initial codepoint accumulator for the first byte.
/// The first byte is special, only want bottom 5 bits for width 2, 4 bits
/// for width 3, and 3 bits for width 4.
fn utf8_first_byte(byte: u8, width: u32) -> u32 {
    u32::from(byte & (0x7F >> width))
}

/// Returns the value of `ch` updated with continuation byte `byte`.
fn utf8_acc_cont_byte(ch: u32, byte: u8) -> u32 {
    (ch << 6) | u32::from(byte & CONT_MASK)
}

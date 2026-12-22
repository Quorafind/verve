//! Boa's lexer cursor that manages the input byte stream.

use crate::source::{ReadChar, UTF8SliceInput};
use boa_ast::{LinearPosition, Position, PositionGroup, SourceText};
use std::io::{self, Error, ErrorKind};

/// Cursor over the source code.
#[derive(Debug)]
pub(super) struct Cursor<R> {
    iter: R,
    pos: Position,
    linear_pos: usize,
    module: bool,
    strict: bool,
    collect_source: bool,
    peeked: [Option<u32>; 4],
    source_collector: SourceText,
}

impl<R> Cursor<R> {
    /// Gets the current position of the cursor in the source code.
    #[inline]
    pub(super) fn pos_group(&self) -> PositionGroup {
        PositionGroup::new(self.pos, self.linear_pos())
    }

    /// Gets the current position of the cursor in the source code.
    #[inline]
    pub(super) const fn pos(&self) -> Position {
        self.pos
    }

    /// Gets the current linear position of the cursor in the source code.
    #[inline]
    pub(super) const fn linear_pos(&self) -> LinearPosition {
        LinearPosition::new(self.linear_pos)
    }

    /// Advances the position to the next column.
    #[inline]
    fn next_column(&mut self) {
        let current_line = self.pos.line_number();
        let next_column = self.pos.column_number() + 1;
        self.pos = Position::new(current_line, next_column);
    }

    /// Advances the position to the next line.
    #[inline]
    fn next_line(&mut self) {
        let next_line = self.pos.line_number() + 1;
        self.pos = Position::new(next_line, 1);
    }

    /// Returns if strict mode is currently active.
    pub(super) const fn strict(&self) -> bool {
        self.strict
    }

    /// Sets the current strict mode.
    pub(super) fn set_strict(&mut self, strict: bool) {
        self.strict = strict;
    }

    /// Returns if the module mode is currently active.
    pub(super) const fn module(&self) -> bool {
        self.module
    }

    /// Sets the current goal symbol to module.
    pub(super) fn set_module(&mut self, module: bool) {
        self.module = module;
        self.strict = module;
    }
}

impl<R: ReadChar> Cursor<R> {
    /// Creates a new Lexer cursor.
    pub(super) fn new(inner: R) -> Self {
        Self::new_at(inner, Position::new(1, 1), LinearPosition::new(0))
    }

    /// Creates a new Lexer cursor starting at a specific source `pos` and `linear_pos`.
    pub(super) fn new_at(inner: R, pos: Position, linear_pos: LinearPosition) -> Self {
        let collect_source = inner.full_utf8_str().is_none();
        Self {
            iter: inner,
            pos,
            linear_pos: linear_pos.pos(),
            strict: false,
            module: false,
            collect_source,
            peeked: [None; 4],
            source_collector: if collect_source {
                SourceText::default()
            } else {
                SourceText::with_capacity(0)
            },
        }
    }

    /// Returns `(full_utf8, byte_offset, pos, linear_pos)` when backed by a validated UTF-8 slice
    /// and no characters are buffered in `peeked`.
    #[inline]
    pub(super) fn utf8_state(&self) -> Option<(&str, usize, Position, LinearPosition)> {
        if self.peeked[0].is_some() {
            return None;
        }
        let full = self.iter.full_utf8_str()?;
        Some((
            full,
            self.iter.utf8_byte_offset(),
            self.pos,
            LinearPosition::new(self.linear_pos),
        ))
    }

    /// Fast-forwards a UTF-8 slice cursor to `(byte_offset, pos, linear_pos)` after pre-parsing.
    #[inline]
    pub(super) fn fast_forward_utf8(
        &mut self,
        byte_offset: usize,
        pos: Position,
        linear_pos: LinearPosition,
    ) {
        let ok = self.iter.seek_utf8_byte_offset(byte_offset);
        debug_assert!(
            ok,
            "fast_forward_utf8 called on non-UTF8SliceInput or invalid offset"
        );
        self.peeked = [None; 4];
        self.pos = pos;
        self.linear_pos = linear_pos.pos();
    }

    /// Returns the full validated UTF-8 source slice when available, allowing callers to build
    /// a lazy UTF-8 `SourceText` without transcoding the whole file to UTF-16 during parsing.
    #[inline]
    pub(super) fn utf8_source(&self) -> Option<&str> {
        self.iter.full_utf8_str()
    }

    /// Takes the collected UTF-16 `SourceText`, materializing from the underlying UTF-8 slice
    /// on demand if collection was deferred.
    pub(super) fn take_source(&mut self) -> SourceText {
        if self.collect_source {
            let replace_with = SourceText::with_capacity(0);
            std::mem::replace(&mut self.source_collector, replace_with)
        } else if let Some(s) = self.iter.full_utf8_str() {
            SourceText::from_code_units(s.encode_utf16().collect())
        } else {
            SourceText::with_capacity(0)
        }
    }

    /// Returns the remaining contiguous UTF-8 bytes when no lookahead characters are buffered.
    #[inline]
    pub(super) fn peek_ascii_slice(&self) -> Option<&[u8]> {
        if self.peeked[0].is_none() {
            self.iter.remaining_utf8_bytes()
        } else {
            None
        }
    }

    /// Peeks a single ASCII byte at `offset` bytes ahead without populating `self.peeked`,
    /// preserving the zero-copy UTF-8 fast path for subsequent tokens.
    #[inline]
    pub(super) fn peek_ascii_byte(&self, offset: usize) -> Option<u8> {
        let b = *self.peek_ascii_slice()?.get(offset)?;
        (b < 128).then_some(b)
    }

    /// Advances `n` pure-ASCII single-line bytes (containing no `\r`, `\n`, or non-ASCII bytes).
    #[inline]
    pub(super) fn advance_ascii_same_line(&mut self, n: usize) {
        debug_assert!(!self.collect_source && self.peeked[0].is_none());
        self.iter.advance_utf8_bytes(n);
        self.linear_pos += n;
        let line = self.pos.line_number();
        #[allow(clippy::cast_possible_truncation)]
        let col = self.pos.column_number() + n as u32;
        self.pos = Position::new(line, col);
    }

    /// Advances a single ASCII `\n` line terminator on the UTF-8 fast path.
    #[inline]
    pub(super) fn advance_ascii_lf(&mut self) {
        debug_assert!(!self.collect_source && self.peeked[0].is_none());
        self.iter.advance_utf8_bytes(1);
        self.linear_pos += 1;
        self.next_line();
    }

    /// Fast zero-allocation UTF-8 string skip (including multi-byte non-ASCII characters such as
    /// CJK text) when no escapes or line terminators appear before the closing `quote`. Used by
    /// the pre-parser once past directive prologues to avoid allocating/interning discarded strings.
    #[inline]
    pub(super) fn skip_utf8_string_no_escape(&mut self, quote: u8) -> bool {
        let Some(rest) = self.peek_ascii_slice() else {
            return false;
        };
        let mut i = 0;
        let mut utf16_units = 0usize;
        let mut cols = 0u32;
        while i < rest.len() {
            let b = rest[i];
            if b < 128 {
                if b == quote {
                    self.iter.advance_utf8_bytes(i + 1);
                    self.linear_pos += utf16_units + 1;
                    let line = self.pos.line_number();
                    self.pos = Position::new(line, self.pos.column_number() + cols + 1);
                    return true;
                }
                if b == b'\\' || b == b'\n' || b == b'\r' {
                    return false;
                }
                i += 1;
                utf16_units += 1;
                cols += 1;
            } else {
                // Decode UTF-8 scalar length from leading byte; reject U+2028/U+2029 (E2 80 A8/A9).
                let width = if b < 0xE0 {
                    2
                } else if b < 0xF0 {
                    if b == 0xE2
                        && rest.get(i + 1) == Some(&0x80)
                        && matches!(rest.get(i + 2), Some(0xA8 | 0xA9))
                    {
                        return false;
                    }
                    3
                } else {
                    4
                };
                if i + width > rest.len() {
                    return false;
                }
                i += width;
                utf16_units += if width == 4 { 2 } else { 1 };
                cols += 1;
            }
        }
        false
    }

    /// Skips any contiguous ASCII horizontal whitespace (` `, `\t`, `\x0B`, `\x0C`).
    #[inline]
    pub(super) fn skip_ascii_whitespace(&mut self) {
        if let Some(rest) = self.peek_ascii_slice() {
            let mut n = 0;
            while n < rest.len() {
                match rest[n] {
                    b' ' | b'\t' | 0x0B | 0x0C => n += 1,
                    _ => break,
                }
            }
            if n > 0 {
                self.advance_ascii_same_line(n);
            }
        }
    }

    /// Fast zero-allocation ASCII identifier scan when `init_byte` was just consumed from the
    /// underlying UTF-8 slice and no unicode escapes or non-ASCII identifier parts follow.
    #[inline]
    pub(super) fn take_ascii_ident_slice(&mut self, init_byte: u8) -> Option<&str> {
        let rest = self.peek_ascii_slice()?;
        let start = self.iter.utf8_byte_offset().checked_sub(1)?;
        let mut n = 0;
        while n < rest.len() {
            let b = rest[n];
            if b < 128 && super::identifier::ASCII_ID_PART[b as usize] {
                n += 1;
            } else {
                break;
            }
        }
        // Defer to the full path if followed by `\u` escape or non-ASCII code point.
        if let Some(&next) = rest.get(n)
            && (next == b'\\' || next >= 128)
        {
            return None;
        }
        let end = start + 1 + n;
        let full = self.iter.full_utf8_str()?;
        if full.as_bytes().get(start) != Some(&init_byte) {
            return None;
        }
        if n > 0 {
            self.advance_ascii_same_line(n);
        }
        // Re-borrow `full` after mutable advance.
        let full = self.iter.full_utf8_str()?;
        Some(&full[start..end])
    }

    /// Fast zero-allocation ASCII string literal scan after the opening quote (`'` or `"`) has
    /// been consumed. Returns `Some(content)` (excluding quotes) and consumes the closing quote
    /// when the literal contains only single-line unescaped ASCII characters.
    #[inline]
    pub(super) fn take_ascii_string_slice(&mut self, quote: u8) -> Option<&str> {
        let rest = self.peek_ascii_slice()?;
        let start = self.iter.utf8_byte_offset();
        let mut n = 0;
        while n < rest.len() {
            let b = rest[n];
            if b == quote {
                self.advance_ascii_same_line(n + 1);
                let full = self.iter.full_utf8_str()?;
                return Some(&full[start..start + n]);
            }
            if b == b'\\' || b == b'\n' || b == b'\r' || b >= 128 {
                return None;
            }
            n += 1;
        }
        None
    }

    /// Fast ASCII decimal integer scan after the initial ASCII digit `init` has been consumed.
    /// Handles `0` and up to 9-digit positive integers (guaranteed to fit `i32`) with zero heap
    /// allocation.
    #[inline]
    pub(super) fn take_ascii_decimal_int(&mut self, init: u8) -> Option<i32> {
        let rest = self.peek_ascii_slice()?;
        if init == b'0' {
            if let Some(&b) = rest.first()
                && (matches!(b, b'.' | b'_' | b'$' | b'\\')
                    || b.is_ascii_alphanumeric()
                    || b >= 128)
            {
                return None;
            }
            return Some(0);
        }
        let mut acc = i32::from(init - b'0');
        let mut n = 0;
        while n < rest.len() {
            let b = rest[n];
            if b.is_ascii_digit() {
                if n >= 8 {
                    return None;
                }
                acc = acc * 10 + i32::from(b - b'0');
                n += 1;
            } else {
                // Any suffix that makes this float, BigInt, separator, or invalid identifier-after-number
                // must go through the full NumberLiteral lexer.
                if matches!(b, b'.' | b'e' | b'E' | b'n' | b'_' | b'$' | b'\\')
                    || b.is_ascii_alphabetic()
                    || b >= 128
                {
                    return None;
                }
                break;
            }
        }
        if n > 0 {
            self.advance_ascii_same_line(n);
        }
        Some(acc)
    }

    /// Fast ASCII prefix skip inside a `//` single-line comment.
    #[inline]
    pub(super) fn skip_ascii_line_comment(&mut self) {
        if let Some(rest) = self.peek_ascii_slice() {
            let mut n = 0;
            while n < rest.len() {
                let b = rest[n];
                if b < 128 && b != b'\r' && b != b'\n' {
                    n += 1;
                } else {
                    break;
                }
            }
            if n > 0 {
                self.advance_ascii_same_line(n);
            }
        }
    }

    /// Fast ASCII prefix skip inside a `/* ... */` multi-line comment. Stops before `*`, `\r`,
    /// `\n`, or non-ASCII bytes.
    #[inline]
    pub(super) fn skip_ascii_block_comment_chunk(&mut self) {
        if let Some(rest) = self.peek_ascii_slice() {
            let mut n = 0;
            while n < rest.len() {
                let b = rest[n];
                if b < 128 && b != b'*' && b != b'\r' && b != b'\n' {
                    n += 1;
                } else {
                    break;
                }
            }
            if n > 0 {
                self.advance_ascii_same_line(n);
            }
        }
    }

    /// Peeks the next n bytes, the maximum number of peeked bytes is 4 (n <= 4).
    pub(super) fn peek_n(&mut self, n: u8) -> Result<&[Option<u32>; 4], Error> {
        let peeked = self.peeked.iter().filter(|c| c.is_some()).count();
        let needs_peek = n as usize - peeked;

        for i in 0..needs_peek {
            let next = self.iter.next_char()?;
            self.peeked[i + peeked] = next;
        }

        Ok(&self.peeked)
    }

    /// Peeks the next UTF-8 character in u32 code point.
    #[inline]
    pub(super) fn peek_char(&mut self) -> Result<Option<u32>, Error> {
        if let Some(c) = self.peeked[0] {
            return Ok(Some(c));
        }
        if let Some(rest) = self.iter.remaining_utf8_bytes() {
            match rest.first() {
                None => return Ok(None),
                Some(&b) if b < 128 => return Ok(Some(u32::from(b))),
                Some(_) => {}
            }
        }

        let next = self.iter.next_char()?;
        self.peeked[0] = next;
        Ok(next)
    }

    pub(super) fn next_if(&mut self, c: u32) -> io::Result<bool> {
        if self.peek_char()? == Some(c) {
            self.next_char()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Applies the predicate to the next character and returns the result.
    /// Returns false if the next character is not a valid ascii or there is no next character.
    /// Otherwise returns the result from the predicate on the ascii in char
    ///
    /// The buffer is not incremented.
    pub(super) fn next_is_ascii_pred<F>(&mut self, pred: &F) -> io::Result<bool>
    where
        F: Fn(char) -> bool,
    {
        Ok(match self.peek_char()? {
            Some(byte) if (0..=0x7F).contains(&byte) =>
            {
                #[allow(clippy::cast_possible_truncation)]
                pred(char::from(byte as u8))
            }
            Some(_) | None => false,
        })
    }

    /// Fills the buffer with all bytes until the stop byte is found.
    /// Returns error when reaching the end of the buffer.
    ///
    /// Note that all bytes up until the stop byte are added to the buffer, including the byte right before.
    pub(super) fn take_until(&mut self, stop: u32, buf: &mut Vec<u32>) -> io::Result<()> {
        loop {
            if self.next_if(stop)? {
                return Ok(());
            } else if let Some(c) = self.next_char()? {
                buf.push(c);
            } else {
                return Err(Error::new(
                    ErrorKind::UnexpectedEof,
                    format!("Unexpected end of file when looking for character {stop}"),
                ));
            }
        }
    }

    /// Fills a mutable slice up to the ends while characters are alphabetic. Returns
    /// the number of characters read, or `N+1` if the buffer was filled but there were
    /// still characters after.
    pub(super) fn take_array_alphabetic<const N: usize>(
        &mut self,
        arr: &mut [u32; N],
    ) -> io::Result<usize> {
        for (i, out) in arr.iter_mut().enumerate() {
            match self.peek_char()? {
                // A..Z | a..z
                Some(0x41..=0x5A | 0x61..=0x7A) => {
                    *out = self.next_char()?.expect("Already checked.");
                }
                _ => return Ok(i),
            }
        }
        // Check the next character and return N+1 if it's alphabetic.
        match self.peek_char() {
            // A..Z | a..z
            Ok(Some(0x41..=0x5A | 0x61..=0x7A)) => Ok(N + 1),
            _ => Ok(N),
        }
    }

    /// Retrieves the next UTF-8 character.
    #[inline]
    pub(crate) fn next_char(&mut self) -> Result<Option<u32>, Error> {
        let ch = if let Some(c) = self.peeked[0] {
            self.peeked[0] = None;
            self.peeked.rotate_left(1);
            Some(c)
        } else {
            self.iter.next_char()?
        };

        if let Some(ch) = ch {
            self.linear_pos += if ch <= 0xFFFF { 1 } else { 2 };
            if self.collect_source {
                self.source_collector.collect_code_point(ch);
            }
        }

        match ch {
            Some(0xD) => {
                // Try to take a newline if it's next, for windows "\r\n" newlines
                // Otherwise, treat as a Mac OS9 bare '\r' newline
                if self.peek_char()? == Some(0xA) {
                    if self.peeked[0].is_some() {
                        self.peeked[0] = None;
                        self.peeked.rotate_left(1);
                    } else {
                        let _ = self.iter.next_char()?;
                    }
                    self.linear_pos += 1;
                    if self.collect_source {
                        self.source_collector.collect_code_point(0xA);
                    }
                }
                self.next_line();
            }
            // '\n' | '\u{2028}' | '\u{2029}'
            Some(0xA | 0x2028 | 0x2029) => self.next_line(),
            Some(_) => self.next_column(),
            _ => {}
        }

        Ok(ch)
    }
}

impl<'a> From<&'a [u8]> for Cursor<UTF8SliceInput<'a>> {
    fn from(input: &'a [u8]) -> Self {
        Self::new(UTF8SliceInput::new(input))
    }
}

//! ECMAScript regular expression flags (`g`, `i`, `m`, `s`, `u`, `y`, `d`).

#![forbid(unsafe_code)]

use crate::RegexError;
use bitflags::bitflags;

bitflags! {
    /// ECMAScript regular expression flags.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct Flags: u8 {
        /// Global search (`g`).
        const GLOBAL      = 1 << 0;
        /// Case-insensitive matching (`i`).
        const IGNORE_CASE = 1 << 1;
        /// Multiline anchors `^` and `$` (`m`).
        const MULTILINE   = 1 << 2;
        /// Dot matches line terminators (`s`).
        const DOT_ALL     = 1 << 3;
        /// Unicode code-point mode (`u`).
        const UNICODE     = 1 << 4;
        /// Sticky match anchored at `start` (`y`).
        const STICKY      = 1 << 5;
        /// Generate match indices (`d`).
        const INDICES     = 1 << 6;
    }
}
impl Flags {
    /// Parses an ECMAScript flags string, rejecting unknown or duplicate flags.
    /// # Errors
    /// Returns [`RegexError::Syntax`] if an unknown or duplicated flag letter is encountered.
    pub fn parse(source: &str) -> Result<Self, RegexError> {
        let mut flags = Self::empty();
        for (pos, ch) in source.char_indices() {
            let bit = match ch {
                'g' => Self::GLOBAL,
                'i' => Self::IGNORE_CASE,
                'm' => Self::MULTILINE,
                's' => Self::DOT_ALL,
                'u' => Self::UNICODE,
                'y' => Self::STICKY,
                'd' => Self::INDICES,
                _ => return Err(RegexError::syntax(pos, "invalid regex flag")),
            };
            if flags.contains(bit) {
                return Err(RegexError::syntax(pos, "duplicate regex flag"));
            }
            flags |= bit;
        }
        Ok(flags)
    }
}

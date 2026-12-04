//! Character classification, ECMAScript case canonicalization, and compiled character classes.

#![forbid(unsafe_code)]

use crate::Flags;

pub(crate) const MAX_CP: u32 = 0x10_FFFF;
const DIGIT_BITS: [u64; 2] = [0x03FF_0000_0000_0000, 0];
pub(crate) const WORD_BITS: [u64; 2] = [0x03FF_0000_0000_0000, 0x07FF_FFFE_87FF_FFFE];
const SPACE_BITS: [u64; 2] = [0x0000_0001_0000_3E00, 0];
const SPACE_LO: [u32; 8] = [0xA0, 0x1680, 0x2000, 0x2028, 0x202F, 0x205F, 0x3000, 0xFEFF];
const SPACE_HI: [u32; 8] = [0xA0, 0x1680, 0x200A, 0x2029, 0x202F, 0x205F, 0x3000, 0xFEFF];

pub(crate) const fn ascii_bit(b: [u64; 2], cp: u32) -> bool {
    cp < 128 && (b[if cp >= 64 { 1 } else { 0 }] >> (cp & 63)) & 1 != 0
}
pub(crate) const fn ascii_char_bits(cp: u32, ic: bool) -> [u64; 2] {
    let mut b = [0u64; 2];
    b[if cp >= 64 { 1 } else { 0 }] |= 1u64 << (cp & 63);
    if ic && matches!(cp, 0x41..=0x5A | 0x61..=0x7A) {
        b[if (cp ^ 32) >= 64 { 1 } else { 0 }] |= 1u64 << ((cp ^ 32) & 63);
    }
    b
}
pub(crate) const fn is_line_terminator(cp: u32) -> bool {
    matches!(cp, 0x0A | 0x0D | 0x2028 | 0x2029)
}
pub(crate) const fn is_word_char(cp: u32, f: Flags) -> bool {
    let ui = f.contains(Flags::UNICODE) && f.contains(Flags::IGNORE_CASE);
    ascii_bit(WORD_BITS, cp) || (ui && matches!(cp, 0x017F | 0x212A))
}
pub(crate) fn canonicalize(cp: u32, uni: bool) -> u32 {
    if cp < 128 {
        return cp - u32::from(matches!(cp, 0x61..=0x7A)) * 32;
    }
    if uni && matches!(cp, 0x017F | 0x212A) {
        return u32::from(if cp == 0x017F { b'S' } else { b'K' });
    }
    let Some(mut u) = char::from_u32(cp).map(char::to_uppercase) else {
        return cp;
    };
    match (u.next(), u.next()) {
        (Some(f), None) if uni || u32::from(f) >= 128 => u32::from(f),
        _ => cp,
    }
}
/// Compiled character class with a 128-bit ASCII fast-path bitmap and non-ASCII ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharClass {
    negated: bool,
    ignore_case: bool,
    unicode: bool,
    ascii_bits: [u64; 2],
    ranges: Vec<(u32, u32)>,
}
impl CharClass {
    /// Creates an empty character class with the given negation and flag configuration.
    #[must_use]
    pub const fn new(negated: bool, ignore_case: bool, unicode: bool) -> Self {
        Self {
            negated,
            ignore_case,
            unicode,
            ascii_bits: [0, 0],
            ranges: Vec::new(),
        }
    }
    /// Returns a 128-bit ASCII bitmap if this class matches only ASCII characters.
    #[must_use]
    pub fn ascii_only_bitmap(&self) -> Option<[u64; 2]> {
        let ok = !self.negated && self.ranges.is_empty() && !(self.unicode && self.ignore_case);
        ok.then_some(self.ascii_bits)
    }
    pub(crate) const fn is_negated(&self) -> bool {
        self.negated
    }
    pub(crate) const fn ascii_bits(&self) -> [u64; 2] {
        self.ascii_bits
    }
    pub(crate) fn ranges(&self) -> &[(u32, u32)] {
        &self.ranges
    }
    /// Returns `true` if non-Unicode JIT matching (`ascii_bits` + `ranges` without
    /// non-ASCII case folding) is bit-for-bit identical to `matches_u32`.
    pub(crate) fn is_jit_compatible(&self) -> bool {
        if !self.ignore_case || self.ranges.is_empty() || self.ranges == [(128, MAX_CP)] {
            return true;
        }
        let is_space = self.ranges.len() == SPACE_LO.len()
            && self
                .ranges
                .iter()
                .copied()
                .eq(SPACE_LO.into_iter().zip(SPACE_HI));
        if is_space {
            return true;
        }
        let mut cur = 128;
        let mut not_space = Vec::with_capacity(SPACE_LO.len() + 1);
        for (lo, hi) in SPACE_LO.into_iter().zip(SPACE_HI) {
            not_space.push((cur, lo - 1));
            cur = hi + 1;
        }
        not_space.push((cur, MAX_CP));
        self.ranges == not_space
    }
    fn or_bits(&mut self, b: [u64; 2]) {
        self.ascii_bits = [self.ascii_bits[0] | b[0], self.ascii_bits[1] | b[1]];
    }
    pub(crate) fn add_range(&mut self, start: u32, end: u32) {
        for cp in start..=end.min(127) {
            self.or_bits(ascii_char_bits(cp, self.ignore_case));
        }
        if end < 128 {
            return;
        }
        let (lo, uni) = (start.max(128), self.unicode);
        self.ranges.push((lo, end));
        if self.ignore_case && end - lo <= 128 {
            for cp in lo..=end {
                let f = canonicalize(cp, uni);
                if f < 128 {
                    self.or_bits(ascii_char_bits(f, true));
                } else if f != cp {
                    self.ranges.push((f, f));
                }
            }
        }
    }
    pub(crate) fn add_shorthand(&mut self, ch: char) -> bool {
        let (b, inv) = match ch {
            'd' | 'D' => (DIGIT_BITS, ch == 'D'),
            'w' | 'W' => (WORD_BITS, ch == 'W'),
            's' | 'S' => (SPACE_BITS, ch == 'S'),
            _ => return false,
        };
        self.or_bits(if inv { [!b[0], !b[1]] } else { b });
        let ui = self.unicode && self.ignore_case;
        match ch {
            'W' if ui => self
                .ranges
                .extend([(128, 0x017E), (0x0180, 0x2129), (0x212B, MAX_CP)]),
            'D' | 'W' => self.ranges.push((128, MAX_CP)),
            's' => self.ranges.extend(SPACE_LO.into_iter().zip(SPACE_HI)),
            'S' => {
                let mut cur = 128;
                for (lo, hi) in SPACE_LO.into_iter().zip(SPACE_HI) {
                    self.ranges.push((cur, lo - 1));
                    cur = hi + 1;
                }
                self.ranges.push((cur, MAX_CP));
            }
            _ => {}
        }
        true
    }
    /// Tests whether a Latin-1 byte matches this character class.
    #[must_use]
    pub fn matches_u8(&self, byte: u8) -> bool {
        self.matches_u32(u32::from(byte))
    }
    /// Tests whether a Unicode code point or UTF-16 code unit matches this character class.
    #[must_use]
    pub fn matches_u32(&self, cp: u32) -> bool {
        if cp < 128 {
            return ascii_bit(self.ascii_bits, cp) ^ self.negated;
        }
        let hit = |c: u32| self.ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&c));
        let fold = || {
            let f = canonicalize(cp, self.unicode);
            ascii_bit(self.ascii_bits, f) || (f != cp && hit(f))
        };
        (hit(cp) || (self.ignore_case && fold())) ^ self.negated
    }
}

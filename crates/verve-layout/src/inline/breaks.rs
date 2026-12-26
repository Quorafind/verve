//! Where a line may break: UAX #14's opportunities, the properties that add to them or take them
//! away (`word-break`, `overflow-wrap`), and the character classes the rules lean on.

use unicode_linebreak::linebreaks;

/// CSS's `word-break`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum WordBreak {
    Normal,
    /// A break is allowed between any two letters.
    BreakAll,
    /// No break between characters of Chinese, Japanese or Korean text.
    KeepAll,
}

impl WordBreak {
    pub(crate) fn parse(text: &str) -> Self {
        match text.trim() {
            "break-all" => Self::BreakAll,
            "keep-all" => Self::KeepAll,
            _ => Self::Normal,
        }
    }
}

/// CSS Text 3 §5.3 `line-break`. The levels that let a line start with more characters come in
/// two forms, since some of those characters are only let through in Chinese and Japanese text.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum LineBreak {
    #[default]
    Auto,
    AutoCj,
    Loose,
    /// `loose`, in Chinese or Japanese.
    LooseCj,
    Normal,
    /// `normal`, in Chinese or Japanese.
    NormalCj,
    Strict,
    StrictCj,
    Anywhere,
}

impl LineBreak {
    /// The level `text` names, for content in the language `lang`.
    pub(crate) fn parse(text: &str, lang: Option<&str>) -> Self {
        let cj = || {
            lang.and_then(|lang| lang.split(['-', '_']).next())
                .is_some_and(|primary| {
                    primary.eq_ignore_ascii_case("ja") || primary.eq_ignore_ascii_case("zh")
                })
        };
        match text.trim().to_ascii_lowercase().as_str() {
            "loose" if cj() => Self::LooseCj,
            "loose" => Self::Loose,
            "normal" if cj() => Self::NormalCj,
            "normal" => Self::Normal,
            "strict" if cj() => Self::StrictCj,
            "strict" => Self::Strict,
            "anywhere" => Self::Anywhere,
            _ if cj() => Self::AutoCj,
            _ => Self::Auto,
        }
    }

    /// Whether this level allows a break between `before` and `after` that UAX #14 forbids.
    pub(crate) fn loosens(self, before: char, after: char) -> bool {
        let (loose, cj) = match self {
            Self::Loose => (true, false),
            Self::LooseCj => (true, true),
            Self::Normal => (false, false),
            Self::NormalCj => (false, true),
            Self::Auto | Self::AutoCj | Self::Strict | Self::StrictCj | Self::Anywhere => {
                return false;
            }
        };
        is_cj_starter(after)
            || (cj && is_cj_hyphen(after))
            || (loose && (is_iteration_mark(after) || is_inseparable(after)))
            || (loose
                && cj
                && (is_centered_punctuation(after)
                    || is_wide_postfix(after)
                    || is_wide_prefix(before)))
    }

    pub(crate) fn forbids_break_before_prefix(self, before: char, after: char) -> bool {
        matches!(self, Self::AutoCj | Self::NormalCj | Self::StrictCj)
            && !before.is_whitespace()
            && is_wide_prefix(after)
    }
}

/// The hyphens of Chinese and Japanese: the wave dash and the katakana-hiragana double hyphen.
fn is_cj_hyphen(ch: char) -> bool {
    matches!(ch, '\u{301C}' | '\u{30A0}')
}

/// `々`, `〻` and the kana iteration marks.
fn is_iteration_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{3005}' | '\u{303B}' | '\u{309D}' | '\u{309E}' | '\u{30FD}' | '\u{30FE}'
    )
}

/// Leaders and ellipses: UAX #14's class `IN`.
fn is_inseparable(ch: char) -> bool {
    matches!(ch, '\u{2024}'..='\u{2026}' | '\u{22EF}' | '\u{FE19}')
}

/// The centred punctuation CSS Text lists: middle dots, colons, and exclamation and question marks.
fn is_centered_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '\u{30FB}' | '\u{FF1A}' | '\u{FF1B}' | '\u{FF65}' | '\u{203C}' | '\u{2047}'
            ..='\u{2049}' | '\u{FF01}' | '\u{FF1F}'
    )
}

/// Suffixes (UAX #14's `PO`) that are East Asian ambiguous, fullwidth or wide.
fn is_wide_postfix(ch: char) -> bool {
    matches!(
        ch,
        '\u{00B0}'
            | '\u{2030}'
            | '\u{2032}'
            | '\u{2033}'
            | '\u{2035}'
            | '\u{2103}'
            | '\u{2109}'
            | '\u{FE6A}'
            | '\u{FF05}'
            | '\u{FFE0}'
    )
}

/// Prefixes (UAX #14's `PR`) that are East Asian ambiguous, fullwidth or wide.
fn is_wide_prefix(ch: char) -> bool {
    matches!(
        ch,
        '\u{00B1}'
            | '\u{20AC}'
            | '\u{2116}'
            | '\u{FE69}'
            | '\u{FF04}'
            | '\u{FFE1}'
            | '\u{FFE5}'
            | '\u{FFE6}'
    )
}

/// UAX #14 Conditional Japanese Starter (`CJ`) characters: small kana and prolonged sound marks
/// that CSS Text 3 §5.3 allows at line start under `line-break: normal` and `line-break: loose`,
/// while prohibiting under `line-break: strict`.
fn is_cj_starter(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3041
            | 0x3043
            | 0x3045
            | 0x3047
            | 0x3049
            | 0x3063
            | 0x3083
            | 0x3085
            | 0x3087
            | 0x308E
            | 0x3095
            | 0x3096
            | 0x30A1
            | 0x30A3
            | 0x30A5
            | 0x30A7
            | 0x30A9
            | 0x30C3
            | 0x30E3
            | 0x30E5
            | 0x30E7
            | 0x30EE
            | 0x30F5
            | 0x30F6
            | 0x30FC
            | 0x31F0..=0x31FF
            | 0xFF67..=0xFF70
    )
}

/// CSS's `overflow-wrap` (and its old name `word-wrap`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum OverflowWrap {
    Normal,
    /// A word too long for a line breaks inside, and that does not shorten its minimum width.
    BreakWord,
    /// A word breaks anywhere when it has to, and its minimum width is one character.
    Anywhere,
}

impl OverflowWrap {
    pub(crate) fn parse(text: &str) -> Self {
        match text.trim() {
            "break-word" => Self::BreakWord,
            "anywhere" => Self::Anywhere,
            _ => Self::Normal,
        }
    }

    /// Whether a word that does not fit a line on its own may be broken inside.
    pub(crate) fn breaks_words(self) -> bool {
        self != Self::Normal
    }
}

/// CSS's `hyphens`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Hyphens {
    None,
    Manual,
    Auto,
}

impl Hyphens {
    pub(crate) fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "none" => Self::None,
            "auto" => Self::Auto,
            _ => Self::Manual,
        }
    }
}

/// Computes automatic hyphenation break offsets (in bytes, relative to `word`) for English/Latin
fn is_ascii_vowel(b: u8) -> bool {
    matches!(b, b'a' | b'e' | b'i' | b'o' | b'u' | b'y')
}

fn is_inseparable_cluster(a: u8, b: u8) -> bool {
    matches!(
        (a, b),
        (b'c' | b's' | b't' | b'p' | b'w', b'h')
            | (b'c', b'k')
            | (b'n', b'g')
            | (b'q', b'u')
            | (b't' | b'd' | b'c' | b'b' | b'p' | b'g' | b'f', b'r')
            | (b'p' | b'c' | b'b' | b'f' | b'g' | b's', b'l')
            | (b's', b't' | b'p' | b'k' | b'c')
    )
}

fn mark_affix_breaks(lower: &[u8], marks: &mut [bool]) -> usize {
    const PREFIXES: &[&[u8]] = &[
        b"counter", b"inter", b"super", b"trans", b"under", b"multi", b"over", b"anti", b"auto",
        b"pre", b"pro", b"sub", b"dis", b"non", b"mis", b"out", b"un", b"in", b"im", b"re", b"de",
        b"ex",
    ];
    const SUFFIXES: &[&[u8]] = &[
        b"tion", b"sion", b"ment", b"ness", b"less", b"able", b"ible", b"ious", b"eous", b"ing",
        b"ity", b"ous", b"ful", b"ize", b"ise", b"ate", b"ive", b"al", b"ic", b"ly",
    ];
    let len = lower.len();
    let mut prefix_end = 0usize;
    for pref in PREFIXES {
        if lower.starts_with(pref) && len >= pref.len() + 3 {
            marks[pref.len()] = true;
            prefix_end = pref.len();
            break;
        }
    }
    let mut tail = len;
    while tail >= 5 {
        let Some(cut) = SUFFIXES.iter().find_map(|suf| {
            (tail >= suf.len() + 2 && lower[..tail].ends_with(suf))
                .then_some(tail - suf.len())
                .filter(|&cut| cut >= 2 && cut + 2 <= len)
        }) else {
            break;
        };
        marks[cut] = true;
        tail = cut;
    }
    prefix_end
}

/// words using common affix boundaries and syllable (VC-CV / V-CV) heuristics.
/// Preserves at least 2 characters before the first break and 2 characters after the last break.
pub(crate) fn hyphenation_points(word: &str) -> Vec<usize> {
    let bytes = word.as_bytes();
    let len = bytes.len();
    if len < 5 || !bytes.iter().all(|b| b.is_ascii_alphabetic()) {
        return Vec::new();
    }
    let lower: Vec<u8> = bytes.iter().map(u8::to_ascii_lowercase).collect();
    let mut marks = vec![false; len];
    let prefix_end = mark_affix_breaks(&lower, &mut marks);

    // Syllable heuristics across the remaining stem: VC-CV and V-CV.
    let mut i = prefix_end.max(1);
    while i + 2 < len {
        if is_ascii_vowel(lower[i]) {
            let mut c = i + 1;
            while c < len && !is_ascii_vowel(lower[c]) {
                c += 1;
            }
            if c < len {
                let consonants = c - (i + 1);
                let cut = if consonants == 1 {
                    Some(i + 1)
                } else if consonants >= 2 {
                    let mut cut = c - 1;
                    if cut > i + 1 && is_inseparable_cluster(lower[cut - 1], lower[cut]) {
                        cut -= 1;
                    }
                    Some(cut)
                } else {
                    None
                };
                if let Some(cut) = cut.filter(|&cut| cut >= 2 && cut + 2 <= len) {
                    marks[cut] = true;
                }
                i = c;
                continue;
            }
        }
        i += 1;
    }

    let mut out = Vec::new();
    let mut last = 0usize;
    for (idx, &flag) in marks.iter().enumerate() {
        if flag && idx >= 2 && idx + 2 <= len && (last == 0 || idx - last >= 2) {
            out.push(idx);
            last = idx;
        }
    }
    out
}

/// The byte positions of `text` where UAX #14 allows a break (before the character that starts
/// there), ascending, without the end of the text. A break the standard demands is in the list
/// too.
pub(crate) fn opportunities(text: &str) -> Vec<usize> {
    linebreaks(text)
        .map(|(at, _)| at)
        .filter(|at| *at > 0 && *at < text.len())
        .collect()
}

/// Han, kana, CJK punctuation, fullwidth forms and Hangul: text that breaks between characters.
pub(crate) fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x11FF
            | 0x2E80..=0x2FDF
            | 0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3100..=0x312F
            | 0x3130..=0x318F
            | 0x31A0..=0x31FF
            | 0x3200..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FFFF
            | 0x30000..=0x3FFFF
    )
}

pub(crate) fn is_hangul(ch: char) -> bool {
    matches!(ch as u32, 0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF)
}

/// A character that is part of the one before it: a combining mark, a joiner, a variation
/// selector, an emoji modifier. A break never comes before it.
pub(crate) fn is_combining(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200C
            | 0x200D
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x1F3FB..=0x1F3FF
            | 0xE0100..=0xE01EF
    )
}

/// Whether a break may be put between `before` and `after` by `word-break: break-all`: between
/// any two letters, numbers and ideographs.
pub(crate) fn splits_letters(before: char, after: char) -> bool {
    let word = |ch: char| !ch.is_whitespace() && !is_combining(ch) && ch != '\u{FFFC}';
    word(before) && word(after) && !is_closing_punctuation(after) && !is_opening_punctuation(before)
}

/// Punctuation that must not start a line.
fn is_closing_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '.' | ','
            | ';'
            | ':'
            | '!'
            | '?'
            | ')'
            | ']'
            | '}'
            | '。'
            | '，'
            | '、'
            | '）'
            | '」'
            | '』'
            | '！'
            | '？'
            | '；'
            | '：'
    )
}

/// Punctuation that must not end a line.
pub(crate) fn is_opening_punctuation(ch: char) -> bool {
    matches!(ch, '(' | '[' | '{' | '（' | '「' | '『' | '【')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_break_follows_each_space() {
        assert_eq!(opportunities("hello big world"), vec![6, 10]);
        assert!(opportunities("unbreakable").is_empty());
    }

    #[test]
    fn a_break_is_allowed_between_ideographs() {
        assert_eq!(opportunities("中文字"), vec![3, 6]);
    }

    #[test]
    fn closing_punctuation_does_not_start_a_line() {
        // `。` is a closing punctuation mark: no break before it.
        assert_eq!(opportunities("中。文"), vec![6]);
    }

    #[test]
    fn a_hyphen_lets_the_line_break_after_it() {
        assert_eq!(opportunities("well-known"), vec![5]);
    }

    #[test]
    fn a_no_break_space_does_not_break() {
        assert!(opportunities("a\u{A0}b").is_empty());
    }

    #[test]
    fn an_object_replacement_character_breaks_on_both_sides() {
        assert_eq!(opportunities("a\u{FFFC}b"), vec![1, 4]);
    }

    #[test]
    fn the_character_classes() {
        assert!(is_cjk('中') && is_cjk('あ') && is_cjk('한') && is_cjk('，'));
        assert!(!is_cjk('a') && !is_cjk('é'));
        assert!(is_hangul('한') && !is_hangul('中'));
        assert!(is_combining('\u{0301}') && is_combining('\u{200D}'));
        assert!(!is_combining('a'));
    }

    #[test]
    fn break_all_splits_letters_but_not_before_closing_marks() {
        assert!(splits_letters('a', 'b'));
        assert!(!splits_letters('a', ' '));
        assert!(!splits_letters(' ', 'a'));
        assert!(!splits_letters('a', '.'));
        assert!(!splits_letters('(', 'a'));
    }

    #[test]
    fn looser_levels_let_more_characters_start_a_line() {
        let loosens =
            |text, lang, before, after| LineBreak::parse(text, lang).loosens(before, after);
        // Small kana: `normal` and `loose`, in any language.
        assert!(loosens("normal", None, '文', 'ょ') && loosens("loose", Some("de"), '文', 'ょ'));
        assert!(!loosens("strict", Some("ja"), '文', 'ょ') && !loosens("auto", None, '文', 'ょ'));
        // The wave dash: `normal` and `loose`, in Chinese and Japanese.
        assert!(
            loosens("normal", Some("ja"), '文', '〜')
                && loosens("loose", Some("zh-Hant"), '文', '〜')
        );
        assert!(!loosens("normal", Some("de"), '文', '〜'));
        // Iteration marks and leaders: `loose`, in any language.
        assert!(loosens("loose", None, '文', '々') && loosens("loose", Some("de"), '文', '…'));
        assert!(!loosens("normal", Some("ja"), '文', '々'));
        // Centred punctuation, suffixes and prefixes: `loose`, in Chinese and Japanese.
        for (before, after) in [('文', '！'), ('文', '％'), ('￥', '文')] {
            assert!(loosens("loose", Some("ja"), before, after));
            assert!(!loosens("loose", None, before, after));
            assert!(!loosens("normal", Some("ja"), before, after));
        }
    }

    #[test]
    fn wide_prefixes_cannot_start_normal_or_strict_chinese_and_japanese_lines() {
        for level in ["auto", "strict", "normal"] {
            let mode = LineBreak::parse(level, Some("ja"));
            assert!(mode.forbids_break_before_prefix('文', '￥'));
            assert!(mode.forbids_break_before_prefix('文', '±'));
            assert!(!mode.forbids_break_before_prefix(' ', '￥'));
            assert!(
                LineBreak::parse(level, Some("zh-Hant")).forbids_break_before_prefix('文', '￥')
            );
        }
        for level in ["auto", "loose", "normal", "strict"] {
            for lang in [None, Some("de"), Some("ko")] {
                assert!(!LineBreak::parse(level, lang).forbids_break_before_prefix('文', '￥'));
            }
        }
        for level in ["loose", "anywhere"] {
            assert!(!LineBreak::parse(level, Some("ja")).forbids_break_before_prefix('文', '￥'));
        }
    }

    #[test]
    fn the_keywords_parse() {
        assert_eq!(WordBreak::parse("break-all"), WordBreak::BreakAll);
        assert_eq!(WordBreak::parse("keep-all"), WordBreak::KeepAll);
        assert_eq!(WordBreak::parse("normal"), WordBreak::Normal);
        assert_eq!(OverflowWrap::parse("anywhere"), OverflowWrap::Anywhere);
        assert!(OverflowWrap::parse("break-word").breaks_words());
        assert!(!OverflowWrap::parse("normal").breaks_words());
    }
}

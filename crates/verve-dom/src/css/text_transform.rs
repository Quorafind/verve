//! CSS Text 3 §2.1 & MathML Core §3.2.1.1 `text-transform` character and string mappings
//! (`uppercase`, `lowercase`, `capitalize`, `full-width`, `full-size-kana`, `math-auto`).

/// Maps a small kana character to its full-size equivalent per CSS Text Level 3 Appendix G.
pub fn full_size_kana(ch: char) -> char {
    match ch as u32 {
        0x3041 => '\u{3042}',
        0x3043 => '\u{3044}',
        0x3045 => '\u{3046}',
        0x3047 => '\u{3048}',
        0x3049 => '\u{304A}',
        0x3063 => '\u{3064}',
        0x3083 => '\u{3084}',
        0x3085 => '\u{3086}',
        0x3087 => '\u{3088}',
        0x308E => '\u{308F}',
        0x3095 => '\u{304B}',
        0x3096 => '\u{3051}',
        0x30A1 => '\u{30A2}',
        0x30A3 => '\u{30A4}',
        0x30A5 => '\u{30A6}',
        0x30A7 => '\u{30A8}',
        0x30A9 => '\u{30AA}',
        0x30C3 => '\u{30C4}',
        0x30E3 => '\u{30E4}',
        0x30E5 => '\u{30E6}',
        0x30E7 => '\u{30E8}',
        0x30EE => '\u{30EF}',
        0x30F5 => '\u{30AB}',
        0x30F6 => '\u{30B1}',
        0x31F0 => '\u{30AF}',
        0x31F1 => '\u{30B7}',
        0x31F2 => '\u{30B9}',
        0x31F3 => '\u{30C8}',
        0x31F4 => '\u{30CC}',
        0x31F5 => '\u{30CF}',
        0x31F6 => '\u{30D2}',
        0x31F7 => '\u{30D5}',
        0x31F8 => '\u{30D8}',
        0x31F9 => '\u{30DB}',
        0x31FA => '\u{30E0}',
        0x31FB => '\u{30E9}',
        0x31FC => '\u{30EA}',
        0x31FD => '\u{30EB}',
        0x31FE => '\u{30EC}',
        0x31FF => '\u{30ED}',
        0x1B132 => '\u{3053}',
        0x1B150 => '\u{3090}',
        0x1B151 => '\u{3091}',
        0x1B152 => '\u{3092}',
        0x1B155 => '\u{30B3}',
        0x1B164 => '\u{30F0}',
        0x1B165 => '\u{30F1}',
        0x1B166 => '\u{30F2}',
        0x1B167 => '\u{30F3}',
        0xFF67 => '\u{FF71}',
        0xFF68 => '\u{FF72}',
        0xFF69 => '\u{FF73}',
        0xFF6A => '\u{FF74}',
        0xFF6B => '\u{FF75}',
        0xFF6C => '\u{FF94}',
        0xFF6D => '\u{FF95}',
        0xFF6E => '\u{FF96}',
        0xFF6F => '\u{FF82}',
        _ => ch,
    }
}

/// Maps a single character to its Mathematical Italic Unicode code point per MathML Core
/// §3.2.1.1 (`text-transform: math-auto`).
pub fn math_auto(ch: char) -> char {
    let cp = ch as u32;
    let mapped = match cp {
        0x41..=0x5A => 0x1D434 + (cp - 0x41),
        0x61..=0x67 => 0x1D44E + (cp - 0x61),
        0x68 => 0x210E,
        0x69..=0x7A => 0x1D456 + (cp - 0x69),
        0x0131 => 0x1D6A4,
        0x0237 => 0x1D6A5,
        0x0391..=0x03A1 => 0x1D6E2 + (cp - 0x0391),
        0x03F4 => 0x1D6F3,
        0x03A3..=0x03A9 => 0x1D6F4 + (cp - 0x03A3),
        0x2207 => 0x1D6FB,
        0x03B1..=0x03C9 => 0x1D6FC + (cp - 0x03B1),
        0x2202 => 0x1D715,
        0x03F5 => 0x1D716,
        0x03D1 => 0x1D717,
        0x03F0 => 0x1D718,
        0x03D5 => 0x1D719,
        0x03F1 => 0x1D71A,
        0x03D6 => 0x1D71B,
        _ => return ch,
    };
    char::from_u32(mapped).unwrap_or(ch)
}

/// Maps ASCII printable characters and common halfwidth punctuation to fullwidth forms per CSS
/// Text Level 3 §2.1 (`text-transform: full-width`).
pub fn full_width(ch: char) -> char {
    match ch as u32 {
        0x20 => '\u{3000}',
        0x21..=0x7E => char::from_u32(0xFF01 + (ch as u32 - 0x21)).unwrap_or(ch),
        0x00A2 => '\u{FFE0}',
        0x00A3 => '\u{FFE1}',
        0x00AC => '\u{FFE2}',
        0x00AF => '\u{FFE3}',
        0x00A6 => '\u{FFE4}',
        0x00A5 => '\u{FFE5}',
        0x20A9 => '\u{FFE6}',
        _ => ch,
    }
}

/// Applies a CSS `text-transform` value string to `text`.
///
/// For `math-auto`, per MathML Core §3.2.1.1 the transform only applies when the whole text node
/// consists of a single Unicode scalar value (`is_single_char_node`).
pub fn apply_text_transform(
    text: &str,
    property: &str,
    turkic: bool,
    is_single_char_node: bool,
) -> String {
    let mut case_mode = "";
    let mut do_full_width = false;
    let mut do_full_size_kana = false;
    let mut do_math_auto = false;
    for tok in property.split_whitespace() {
        if tok.eq_ignore_ascii_case("uppercase") {
            case_mode = "uppercase";
        } else if tok.eq_ignore_ascii_case("lowercase") {
            case_mode = "lowercase";
        } else if tok.eq_ignore_ascii_case("capitalize") {
            case_mode = "capitalize";
        } else if tok.eq_ignore_ascii_case("full-width") {
            do_full_width = true;
        } else if tok.eq_ignore_ascii_case("full-size-kana") {
            do_full_size_kana = true;
        } else if tok.eq_ignore_ascii_case("math-auto") {
            do_math_auto = true;
        }
    }
    if do_math_auto {
        if is_single_char_node {
            let mut chars = text.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                return math_auto(ch).to_string();
            }
        }
        return text.to_owned();
    }
    let mut current = match case_mode {
        "uppercase" if turkic => text.replace('i', "\u{130}").to_uppercase(),
        "uppercase" => text.to_uppercase(),
        "lowercase" if turkic => text
            .replace('I', "\u{131}")
            .replace('\u{130}', "i")
            .to_lowercase(),
        "lowercase" => text.to_lowercase(),
        "capitalize" => capitalize(text),
        _ => text.to_owned(),
    };
    if do_full_size_kana {
        current = current.chars().map(full_size_kana).collect();
    }
    if do_full_width {
        current = current.chars().map(full_width).collect();
    }
    current
}

fn capitalize(text: &str) -> String {
    let mut start = true;
    text.chars()
        .map(|c| {
            let up = start && c.is_alphabetic();
            start = !c.is_alphanumeric();
            if up {
                c.to_uppercase().collect::<String>()
            } else {
                c.to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_size_kana_and_math_auto_tables_work() {
        assert_eq!(full_size_kana('ぁ'), 'あ');
        assert_eq!(full_size_kana('\u{1B132}'), '\u{3053}');
        assert_eq!(full_size_kana('\u{FF6F}'), '\u{FF82}');
        assert_eq!(math_auto('A'), '\u{1D434}');
        assert_eq!(math_auto('h'), '\u{210E}');
        assert_eq!(math_auto('\u{2202}'), '\u{1D715}');
        assert_eq!(
            apply_text_transform("h", "math-auto", false, true),
            "\u{210E}"
        );
        assert_eq!(apply_text_transform("hh", "math-auto", false, false), "hh");
        assert_eq!(
            apply_text_transform("ぁ", "full-size-kana", false, true),
            "あ"
        );
    }
}

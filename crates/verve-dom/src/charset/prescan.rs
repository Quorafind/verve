//! The prescan of a document's first bytes for the encoding a `<meta>` names (HTML § 13.2.3.2),
//! before the document is read as text.

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252, X_USER_DEFINED};

/// What the prescan reads: a document's first 1024 bytes, and where it is in them.
struct Bytes<'a> {
    bytes: &'a [u8],
    at: usize,
}

/// The bytes ran out before what was begun ended: the prescan finds nothing.
struct RanOut;

/// The bytes the prescan counts as space: tab, line feed, form feed, carriage return, space.
fn is_space(byte: u8) -> bool {
    matches!(byte, 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

/// Where `needle` first is in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

impl<'a> Bytes<'a> {
    fn byte(&self) -> Result<u8, RanOut> {
        self.bytes.get(self.at).copied().ok_or(RanOut)
    }

    fn rest(&self) -> &'a [u8] {
        &self.bytes[self.at.min(self.bytes.len())..]
    }

    /// Moves to the next byte that is space or `>`.
    fn advance_to_space_or_end(&mut self) -> Result<(), RanOut> {
        let found = self.rest().iter().position(|b| is_space(*b) || *b == b'>');
        self.at += found.ok_or(RanOut)?;
        Ok(())
    }

    /// The next attribute of a tag, "getting an attribute" (HTML § 13.2.3.2): its name and value,
    /// lowercased; none at the tag's `>`, where it stops.
    fn attribute(&mut self) -> Result<Option<(String, String)>, RanOut> {
        while is_space(self.byte()?) || self.byte()? == b'/' {
            self.at += 1;
        }
        if self.byte()? == b'>' {
            return Ok(None);
        }
        let mut name = String::new();
        loop {
            match self.byte()? {
                b'=' if !name.is_empty() => {
                    self.at += 1;
                    return self.value(name).map(Some);
                }
                byte if is_space(byte) => break,
                b'/' | b'>' => return Ok(Some((name, String::new()))),
                byte => name.push(char::from(byte.to_ascii_lowercase())),
            }
            self.at += 1;
        }
        while is_space(self.byte()?) {
            self.at += 1;
        }
        if self.byte()? != b'=' {
            return Ok(Some((name, String::new())));
        }
        self.at += 1;
        self.value(name).map(Some)
    }

    /// An attribute's value, after its `=`: quoted, or up to space or `>`.
    fn value(&mut self, name: String) -> Result<(String, String), RanOut> {
        while is_space(self.byte()?) {
            self.at += 1;
        }
        let mut value = String::new();
        match self.byte()? {
            quote @ (b'"' | b'\'') => {
                self.at += 1;
                loop {
                    let byte = self.byte()?;
                    self.at += 1;
                    if byte == quote {
                        return Ok((name, value));
                    }
                    value.push(char::from(byte.to_ascii_lowercase()));
                }
            }
            b'>' => return Ok((name, value)),
            byte => {
                value.push(char::from(byte.to_ascii_lowercase()));
                self.at += 1;
            }
        }
        loop {
            match self.byte()? {
                byte if is_space(byte) || byte == b'>' => return Ok((name, value)),
                byte => value.push(char::from(byte.to_ascii_lowercase())),
            }
            self.at += 1;
        }
    }

    /// The prescan's loop: comments, `<meta>`s and other tags, one after another.
    fn scan(&mut self) -> Result<Option<&'static Encoding>, RanOut> {
        while self.at < self.bytes.len() {
            let rest = self.rest();
            let letter_at = |i: usize| rest.get(i).is_some_and(u8::is_ascii_alphabetic);
            if rest.starts_with(b"<!--") {
                // To the `>` of the first `-->` after the `<`: `<!-->` closes itself.
                self.at += 2 + find(&rest[2..], b"-->").ok_or(RanOut)? + 2;
            } else if rest.len() > 5
                && rest[..5].eq_ignore_ascii_case(b"<meta")
                && (is_space(rest[5]) || rest[5] == b'/')
            {
                self.at += 6;
                if let Some(found) = self.meta()? {
                    return Ok(Some(found));
                }
            } else if rest.first() == Some(&b'<')
                && (letter_at(1) || (rest.get(1) == Some(&b'/') && letter_at(2)))
            {
                self.advance_to_space_or_end()?;
                while self.attribute()?.is_some() {}
            } else if rest.starts_with(b"<!") || rest.starts_with(b"</") || rest.starts_with(b"<?")
            {
                self.at += find(rest, b">").ok_or(RanOut)?;
            }
            self.at += 1;
        }
        Ok(None)
    }

    /// What a `<meta>`'s attributes, from here to its `>`, say the encoding is.
    fn meta(&mut self) -> Result<Option<&'static Encoding>, RanOut> {
        let mut seen: Vec<String> = Vec::new();
        let mut got_pragma = false;
        let mut need_pragma = None;
        // None until an attribute names one; `Some(None)` when one named none.
        let mut charset: Option<Option<&'static Encoding>> = None;
        while let Some((name, value)) = self.attribute()? {
            if seen.contains(&name) {
                continue;
            }
            match name.as_str() {
                "http-equiv" if value == "content-type" => got_pragma = true,
                "content" if charset.is_none() => {
                    if let Some(found) = charset_in_content(&value) {
                        charset = Some(Some(found));
                        need_pragma = Some(true);
                    }
                }
                "charset" => {
                    charset = Some(Encoding::for_label(value.as_bytes()));
                    need_pragma = Some(false);
                }
                _ => {}
            }
            seen.push(name);
        }
        Ok(match (need_pragma, charset) {
            (Some(true), _) if !got_pragma => None,
            (Some(_), Some(Some(found))) => Some(found),
            _ => None,
        })
    }
}

/// The encoding a `<meta charset>` or `<meta http-equiv=content-type content=…>` in `bytes`
/// names, `bytes` being a document's first 1024; none when none names one, or the bytes end
/// inside a tag or comment. UTF-16 stands for UTF-8 there (a document that says it is UTF-16
/// in ASCII bytes is not), and x-user-defined for windows-1252.
pub(super) fn prescan(bytes: &[u8]) -> Option<&'static Encoding> {
    let found = Bytes { bytes, at: 0 }.scan().ok().flatten()?;
    Some(if found == UTF_16BE || found == UTF_16LE {
        UTF_8
    } else if found == X_USER_DEFINED {
        WINDOWS_1252
    } else {
        found
    })
}

/// The encoding a `<meta http-equiv=content-type>`'s `content` names, "extracting a character
/// encoding from a meta element" (HTML § 2.5.5): the first `charset=`, its value quoted or up to
/// space or `;`.
pub(crate) fn charset_in_content(content: &str) -> Option<&'static Encoding> {
    let s = content.as_bytes();
    let mut at = 0;
    loop {
        at += find_ignore_case(&s[at..], b"charset")? + "charset".len();
        while s.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        if s.get(at) != Some(&b'=') {
            continue;
        }
        at += 1;
        while s.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        return match *s.get(at)? {
            quote @ (b'"' | b'\'') => {
                let end = s[at + 1..].iter().position(|b| *b == quote)?;
                Encoding::for_label(&s[at + 1..at + 1 + end])
            }
            _ => {
                let end = s[at..]
                    .iter()
                    .position(|b| b.is_ascii_whitespace() || *b == b';')
                    .map_or(s.len(), |end| at + end);
                Encoding::for_label(&s[at..end])
            }
        };
    }
}

/// Where `needle`, in lower case, first is in `haystack`, whatever the case of its letters.
fn find_ignore_case(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use encoding_rs::{EUC_JP, ISO_8859_2, SHIFT_JIS, UTF_8, WINDOWS_1251, WINDOWS_1252};

    use super::prescan;

    #[test]
    fn finds_the_encoding_a_meta_names() {
        assert_eq!(prescan(b"<meta charset=shift_jis>"), Some(SHIFT_JIS));
        assert_eq!(
            prescan(b"<!DOCTYPE html><META CHARSET='EUC-JP'>"),
            Some(EUC_JP)
        );
        assert_eq!(
            prescan(b"<meta http-equiv=Content-Type content='text/html; charset=windows-1251'>"),
            Some(WINDOWS_1251)
        );
        // The pragma comes after the content: the order does not matter.
        assert_eq!(
            prescan(b"<meta content=\"text/html;charset=iso-8859-2\" http-equiv=\"content-type\">"),
            Some(ISO_8859_2)
        );
        // UTF-16 named in ASCII bytes is UTF-8; x-user-defined is windows-1252.
        assert_eq!(prescan(b"<meta charset=utf-16le>"), Some(UTF_8));
        assert_eq!(
            prescan(b"<meta charset=x-user-defined>"),
            Some(WINDOWS_1252)
        );
    }

    #[test]
    fn passes_over_what_names_no_encoding() {
        // A content without the pragma, a comment, another tag's attribute, an unknown label.
        assert_eq!(prescan(b"<meta content='text/html; charset=koi8-r'>"), None);
        assert_eq!(prescan(b"<!-- <meta charset=koi8-r> --><p>"), None);
        assert_eq!(prescan(b"<p title='<meta charset=koi8-r>'>"), None);
        assert_eq!(
            prescan(b"<meta charset=bogus><meta charset=euc-jp>"),
            Some(EUC_JP)
        );
        // `<!-->` closes itself; a tag the bytes end inside of finds nothing.
        assert_eq!(prescan(b"<!--><meta charset=euc-jp>"), Some(EUC_JP));
        assert_eq!(prescan(b"<meta charset=euc-jp"), None);
        // The first `charset` attribute counts, a later one with the same name does not.
        assert_eq!(
            prescan(b"<meta charset=euc-jp charset=shift_jis>"),
            Some(EUC_JP)
        );
    }
}

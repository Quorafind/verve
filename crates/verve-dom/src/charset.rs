//! Encodings: the one a document's bytes are in, and its subresources' (HTML § 13.2.3, CSS Syntax
//! § 3.2, Encoding § 4), each document's for what asks it afterwards (`characterSet`), and the
//! URLs a document parses, whose query goes out in its encoding (HTML's "encoding-parsing a
//! URL", URL § 4.4).

mod prescan;

use std::borrow::Cow;
use std::collections::HashMap;

use encoding_rs::{EncoderResult, Encoding, ISO_2022_JP, UTF_8, UTF_16BE, UTF_16LE, WINDOWS_1252};
use url::Url;

use crate::dom::{Dom, NodeId};

/// The encodings the documents of an arena were read in, but for UTF-8 ones, which most are.
#[derive(Clone, Debug, Default)]
pub(crate) struct DocumentEncodings(HashMap<NodeId, &'static Encoding>);

impl DocumentEncodings {
    /// Lets go of what a freed node's document was read in.
    pub(crate) fn forget(&mut self, id: NodeId) {
        if !self.0.is_empty() {
            self.0.remove(&id);
        }
    }
}

impl Dom {
    /// The encoding the document `doc` was read in: UTF-8 for one made rather than read.
    pub(crate) fn document_encoding(&self, doc: NodeId) -> &'static Encoding {
        self.encodings.0.get(&doc).copied().unwrap_or(UTF_8)
    }

    /// Notes the encoding the document `doc` was read in.
    pub(crate) fn set_document_encoding(&mut self, doc: NodeId, encoding: &'static Encoding) {
        if encoding == UTF_8 {
            self.encodings.0.remove(&doc);
        } else {
            self.encodings.0.insert(doc, encoding);
        }
    }

    /// The encoding of the document `node` is in, or else of the window's.
    pub(crate) fn encoding_of(&self, node: NodeId) -> &'static Encoding {
        self.document_encoding(self.document_of(node).unwrap_or(self.document))
    }
}

/// The value of the `charset` parameter of a `Content-Type`.
fn charset_param(content_type: &str) -> Option<&str> {
    content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches(|c| c == '"' || c == '\''))
    })
}

/// The encoding the `charset` of a `Content-Type` names.
fn declared(content_type: Option<&str>) -> Option<&'static Encoding> {
    Encoding::for_label(charset_param(content_type?)?.as_bytes())
}

/// A document's text, and the encoding it is in (HTML § 13.2.3.1, the encoding sniffing
/// algorithm). A byte order mark says which; else the `charset` of its `Content-Type`; else a
/// `<meta>` in its first 1024 bytes; else `parent`, the encoding of the same-origin document whose
/// frame it is in. Else, for a document of the user's own (`local`: not from the network, which
/// browsers sniff UTF-8 for, as they do `file:`), UTF-8 if its bytes are UTF-8; else
/// windows-1252, the default of an English browser.
pub(crate) fn read_document(
    bytes: &[u8],
    content_type: Option<&str>,
    local: bool,
    parent: Option<&'static Encoding>,
) -> (String, &'static Encoding) {
    let encoding = document_encoding(bytes, content_type, local, parent);
    // A byte order mark wins over what was declared.
    let (text, used, _) = encoding.decode(bytes);
    (text.into_owned(), used)
}

/// The encoding [`read_document`] reads a document in, from its first bytes: all of them, or at
/// least the first 1024 unless its `Content-Type` names one ([`declares_encoding`]). A byte order
/// mark is not looked for: the decoder that reads the document finds it.
pub(crate) fn document_encoding(
    first: &[u8],
    content_type: Option<&str>,
    local: bool,
    parent: Option<&'static Encoding>,
) -> &'static Encoding {
    declared(content_type)
        .or_else(|| prescan::prescan(&first[..first.len().min(1024)]))
        .unwrap_or_else(|| undeclared(first, local, parent))
}

/// Whether a `Content-Type` names the encoding of what it heads.
pub(crate) fn declares_encoding(content_type: Option<&str>) -> bool {
    declared(content_type).is_some()
}

/// A text document's text (`text/plain` and the like), and the encoding it is in: as
/// [`read_document`], without looking for a `<meta>`, which text has none of.
pub(crate) fn read_text(
    bytes: &[u8],
    content_type: Option<&str>,
    local: bool,
    parent: Option<&'static Encoding>,
) -> (String, &'static Encoding) {
    let encoding = declared(content_type).unwrap_or_else(|| undeclared(bytes, local, parent));
    let (text, used, _) = encoding.decode(bytes);
    (text.into_owned(), used)
}

/// The encoding an XML declaration at the start of `bytes` names.
pub(crate) fn xml_declared(bytes: &[u8]) -> Option<&'static Encoding> {
    let head = &bytes[..bytes.len().min(1024)];
    let rest = head.strip_prefix(b"<?xml")?;
    let end = rest.windows(2).position(|w| w == b"?>")?;
    let declaration = std::str::from_utf8(&rest[..end]).ok()?;
    let at = declaration.find("encoding")?;
    let value = declaration[at + "encoding".len()..]
        .trim_start()
        .strip_prefix('=')?
        .trim_start();
    let quote = value.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let value = &value[1..];
    let label = &value[..value.find(quote)?];
    Encoding::for_label(label.as_bytes())
}

/// An XML document's text, and the encoding it is in: a byte order mark wins first, then the
/// `charset` of its `Content-Type`, then its XML declaration, else UTF-8.
pub(crate) fn read_xml(bytes: &[u8], content_type: Option<&str>) -> (String, &'static Encoding) {
    let encoding = declared(content_type)
        .or_else(|| xml_declared(bytes))
        .unwrap_or(UTF_8);
    let (text, used, _) = encoding.decode(bytes);
    (text.into_owned(), used)
}

/// The encoding of a document that says none: its parent's, unless that is UTF-16, which a
/// document without a byte order mark cannot be in; else UTF-8 for a local one that is UTF-8;
/// else windows-1252.
fn undeclared(bytes: &[u8], local: bool, parent: Option<&'static Encoding>) -> &'static Encoding {
    match parent {
        Some(parent) if parent != UTF_16BE && parent != UTF_16LE => parent,
        _ if local && std::str::from_utf8(bytes).is_ok() => UTF_8,
        _ => WINDOWS_1252,
    }
}

/// A classic script's text (HTML's "fetch a classic script"): a byte order mark says which
/// encoding it is in, else the `charset` of its `Content-Type`, else `fallback`, its element's
/// `charset` or its document's encoding.
pub(crate) fn read_script(
    bytes: &[u8],
    content_type: Option<&str>,
    fallback: &'static Encoding,
) -> String {
    let encoding = declared(content_type).unwrap_or(fallback);
    encoding.decode(bytes).0.into_owned()
}

/// A module script's text: UTF-8, whatever it says (HTML's "fetch a single module script").
pub(crate) fn read_module(bytes: &[u8]) -> String {
    UTF_8.decode_with_bom_removal(bytes).0.into_owned()
}

/// A style sheet's text (CSS Syntax § 3.2): a byte order mark says which encoding it is in, else
/// the `charset` of its `Content-Type`, else its own `@charset`, else `environment`, the encoding
/// of the document that links it.
pub(crate) fn read_style_sheet(
    bytes: &[u8],
    content_type: Option<&str>,
    environment: &'static Encoding,
) -> String {
    let encoding = declared(content_type)
        .or_else(|| at_charset(bytes))
        .unwrap_or(environment);
    encoding.decode(bytes).0.into_owned()
}

/// The encoding a style sheet's `@charset "…";`, its very first bytes, names. UTF-16 named in
/// ASCII bytes stands for UTF-8.
fn at_charset(bytes: &[u8]) -> Option<&'static Encoding> {
    let rest = bytes[..bytes.len().min(1024)].strip_prefix(b"@charset \"")?;
    let end = rest.windows(2).position(|w| w == b"\";")?;
    let found = Encoding::for_label(&rest[..end])?;
    Some(if found == UTF_16BE || found == UTF_16LE {
        UTF_8
    } else {
        found
    })
}

/// The encoding a `<meta>` in the first 1024 bytes of an HTML document names (HTML's
/// prescan), if any.
pub(crate) fn prescan_bytes(bytes: &[u8]) -> Option<&'static Encoding> {
    prescan::prescan(&bytes[..bytes.len().min(1024)])
}

/// The encoding a label names, as an element's `charset` or a form's `accept-charset` gives it.
pub(crate) fn labelled(label: &str) -> Option<&'static Encoding> {
    Encoding::for_label(label.as_bytes())
}

/// `input` parsed against `base`, with its query in `encoding` (HTML's "encoding-parsing a URL"):
/// a code point the encoding lacks goes as `%26%23`, its number and `%3B`, as `&#…;` would.
pub(crate) fn parse_url(
    base: &Url,
    input: &str,
    encoding: &'static Encoding,
) -> Result<Url, url::ParseError> {
    let encoding = encoding.output_encoding();
    if encoding == UTF_8 {
        return base.join(input);
    }
    let encode: &dyn Fn(&str) -> Cow<'_, [u8]> = &|query| encode_query(encoding, query);
    Url::options()
        .base_url(Some(base))
        .encoding_override(Some(encode))
        .parse(input)
}

/// A URL's query in `encoding`, which the URL parser percent-encodes after.
fn encode_query<'a>(encoding: &'static Encoding, query: &'a str) -> Cow<'a, [u8]> {
    // ISO-2022-JP leaves out a few ASCII controls; every other encoding has ASCII as it is.
    if query.is_ascii() && encoding != ISO_2022_JP {
        return Cow::Borrowed(query.as_bytes());
    }
    let mut encoder = encoding.new_encoder();
    let mut out = Vec::with_capacity(query.len() + 8);
    let mut rest = query;
    loop {
        let room = encoder
            .max_buffer_length_from_utf8_without_replacement(rest.len())
            .unwrap_or(rest.len() * 4 + 8);
        out.reserve(room);
        let (result, read) =
            encoder.encode_from_utf8_to_vec_without_replacement(rest, &mut out, true);
        rest = &rest[read..];
        match result {
            EncoderResult::InputEmpty => return Cow::Owned(out),
            EncoderResult::OutputFull => {}
            EncoderResult::Unmappable(c) => {
                out.extend_from_slice(format!("%26%23{}%3B", u32::from(c)).as_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use encoding_rs::{
        EUC_KR, ISO_2022_JP, SHIFT_JIS, UTF_8, UTF_16LE, WINDOWS_1251, WINDOWS_1252,
    };
    use url::Url;

    use super::{parse_url, read_document, read_style_sheet, read_text};

    #[test]
    fn reads_a_document_in_the_encoding_it_says_it_is_in() {
        // A byte order mark, then the header, then a meta.
        let (text, used) = read_document(
            b"\xFF\xFEH\x00i\x00",
            Some("text/html; charset=euc-kr"),
            false,
            None,
        );
        assert_eq!((text.as_str(), used), ("Hi", UTF_16LE));
        let (text, used) = read_document(
            b"Fran\xe7ais \x80",
            Some("text/html; charset=ISO-8859-1"),
            false,
            None,
        );
        assert_eq!(
            (text.as_str(), used),
            ("Fran\u{e7}ais \u{20ac}", WINDOWS_1252)
        );
        let (text, used) = read_document(
            b"<meta charset=shift_jis>\x82\xa0",
            Some("text/html"),
            false,
            None,
        );
        assert_eq!(
            (text.as_str(), used),
            ("<meta charset=shift_jis>\u{3042}", SHIFT_JIS)
        );
        // Nothing said: windows-1252 from the network, even for UTF-8 bytes; a local file's
        // UTF-8 is sniffed.
        let utf8 = "\u{20ac}".as_bytes();
        assert_eq!(read_document(utf8, None, false, None).1, WINDOWS_1252);
        assert_eq!(read_document(utf8, None, true, None).1, UTF_8);
        assert_eq!(read_document(b"\x80", None, true, None).1, WINDOWS_1252);
        // A frame's document that says nothing is in its parent's encoding, but for UTF-16;
        // what it says wins. Text says nothing in a meta.
        assert_eq!(
            read_document(b"x", None, false, Some(SHIFT_JIS)).1,
            SHIFT_JIS
        );
        assert_eq!(
            read_document(b"x", None, false, Some(UTF_16LE)).1,
            WINDOWS_1252
        );
        let declared = read_document(b"<meta charset=euc-kr>", None, false, Some(SHIFT_JIS));
        assert_eq!(declared.1, EUC_KR);
        let text = read_text(b"<meta charset=euc-kr>", None, false, Some(SHIFT_JIS));
        assert_eq!(text.1, SHIFT_JIS);
    }

    #[test]
    fn reads_a_style_sheet_by_its_charset_rule() {
        assert_eq!(
            read_style_sheet(b"@charset \"windows-1251\"; \xe6", None, UTF_8),
            "@charset \"windows-1251\"; \u{436}"
        );
        assert_eq!(
            read_style_sheet(b"p { content: '\xe6' }", None, WINDOWS_1251),
            "p { content: '\u{436}' }"
        );
    }

    #[test]
    fn encodes_a_query_in_the_document_encoding() {
        let base = Url::parse("https://example.com/").unwrap();
        let url = parse_url(&base, "?\u{3042}\u{d55c}", SHIFT_JIS).unwrap();
        assert_eq!(url.query(), Some("%82%A0%26%2354620%3B"));
        let url = parse_url(&base, "?\u{d55c}", EUC_KR).unwrap();
        assert_eq!(url.query(), Some("%C7%D1"));
        // The path is UTF-8 whatever the encoding; ISO-2022-JP goes back to ASCII at the end.
        let url = parse_url(&base, "/\u{3042}?\u{3042}", ISO_2022_JP).unwrap();
        assert_eq!(
            (url.path(), url.query()),
            ("/%E3%81%82", Some("%1B$B$%22%1B(B"))
        );
        assert_eq!(
            parse_url(&base, "?\u{3042}", UTF_8).unwrap().query(),
            Some("%E3%81%82")
        );
    }
}

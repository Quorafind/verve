//! MIME types as the MIME Sniffing standard parses and writes them, and the one a header list
//! names (the Fetch standard's "extract a MIME type"): what `XMLHttpRequest` decodes a response
//! by, rewrites a request's `charset` in, and types a `Blob` with.

/// A parsed MIME type: its type and subtype lower-cased, its parameters in order, names
/// lower-cased, the first of a name kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mime {
    kind: String,
    subtype: String,
    params: Vec<(String, String)>,
}

/// HTTP whitespace.
const WHITESPACE: &[char] = &['\t', '\n', '\r', ' '];

/// An HTTP token code point.
fn token(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

/// What a quoted parameter value may hold.
fn quoted_point(c: char) -> bool {
    c == '\t' || (' '..='~').contains(&c) || ('\u{80}'..='\u{ff}').contains(&c)
}

impl Mime {
    /// `input` parsed, or `None` for a failure.
    pub(crate) fn parse(input: &str) -> Option<Self> {
        let input: Vec<char> = input.trim_matches(WHITESPACE).chars().collect();
        let mut at = 0;
        let kind: String = take_while(&input, &mut at, |c| c != '/');
        if kind.is_empty() || !kind.chars().all(token) || at >= input.len() {
            return None;
        }
        at += 1;
        let subtype: String = take_while(&input, &mut at, |c| c != ';');
        let subtype = subtype.trim_end_matches(WHITESPACE).to_owned();
        if subtype.is_empty() || !subtype.chars().all(token) {
            return None;
        }
        let mut mime = Self {
            kind: kind.to_ascii_lowercase(),
            subtype: subtype.to_ascii_lowercase(),
            params: Vec::new(),
        };
        while at < input.len() {
            at += 1;
            take_while(&input, &mut at, |c| WHITESPACE.contains(&c));
            let name = take_while(&input, &mut at, |c| c != ';' && c != '=').to_ascii_lowercase();
            if at < input.len() {
                if input[at] == ';' {
                    continue;
                }
                at += 1;
            }
            if at >= input.len() {
                break;
            }
            let value = if input[at] == '"' {
                let value = quoted(&input, &mut at);
                take_while(&input, &mut at, |c| c != ';');
                value
            } else {
                let value = take_while(&input, &mut at, |c| c != ';');
                let value = value.trim_end_matches(WHITESPACE).to_owned();
                if value.is_empty() {
                    continue;
                }
                value
            };
            if !name.is_empty()
                && name.chars().all(token)
                && value.chars().all(quoted_point)
                && !mime.params.iter().any(|(n, _)| *n == name)
            {
                mime.params.push((name, value));
            }
        }
        Some(mime)
    }

    /// `type/subtype`.
    pub(crate) fn essence(&self) -> String {
        format!("{}/{}", self.kind, self.subtype)
    }

    /// The value of the parameter `name` (lower-case), if there is one.
    pub(crate) fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// Sets the parameter `name` (lower-case) to `value`, in its place if it has one.
    pub(crate) fn set_param(&mut self, name: &str, value: &str) {
        match self.params.iter_mut().find(|(n, _)| n == name) {
            Some(param) => param.1 = value.to_owned(),
            None => self.params.push((name.to_owned(), value.to_owned())),
        }
    }

    /// An HTML MIME type: `text/html`.
    pub(crate) fn is_html(&self) -> bool {
        self.kind == "text" && self.subtype == "html"
    }

    /// An XML MIME type: `text/xml`, `application/xml`, or a subtype ending in `+xml`.
    pub(crate) fn is_xml(&self) -> bool {
        self.subtype.ends_with("+xml")
            || (self.subtype == "xml" && matches!(self.kind.as_str(), "text" | "application"))
    }

    /// The type written out, a value that is not a token quoted.
    pub(crate) fn serialize(&self) -> String {
        let mut out = self.essence();
        for (name, value) in &self.params {
            out.push(';');
            out.push_str(name);
            out.push('=');
            if !value.is_empty() && value.chars().all(token) {
                out.push_str(value);
            } else {
                out.push('"');
                for c in value.chars() {
                    if c == '"' || c == '\\' {
                        out.push('\\');
                    }
                    out.push(c);
                }
                out.push('"');
            }
        }
        out
    }

    /// The MIME type a header list's `Content-Type` names (Fetch's "extract a MIME type"):
    /// each of its values in turn, a later one of the same essence keeping an earlier
    /// `charset`; `None` when it has none that parses.
    pub(crate) fn of_headers(headers: &[(String, String)]) -> Option<Self> {
        let values: Vec<&str> = headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.as_str())
            .collect();
        if values.is_empty() {
            return None;
        }
        let mut found: Option<Self> = None;
        let mut essence = String::new();
        let mut charset: Option<String> = None;
        for value in split_values(&values.join(", ")) {
            let Some(mut mime) = Self::parse(&value) else {
                continue;
            };
            if mime.essence() == "*/*" {
                continue;
            }
            if mime.essence() != essence {
                charset = mime.param("charset").map(str::to_owned);
                essence = mime.essence();
            } else if mime.param("charset").is_none()
                && let Some(charset) = &charset
            {
                mime.set_param("charset", charset);
            }
            found = Some(mime);
        }
        found
    }
}

/// The code points from `at` while `keep` holds, `at` moved past them.
fn take_while(input: &[char], at: &mut usize, keep: impl Fn(char) -> bool) -> String {
    let start = *at;
    while *at < input.len() && keep(input[*at]) {
        *at += 1;
    }
    input[start..*at].iter().collect()
}

/// An HTTP quoted string from `at`, its value without quotes and escapes.
fn quoted(input: &[char], at: &mut usize) -> String {
    let mut value = String::new();
    *at += 1;
    loop {
        value.push_str(&take_while(input, at, |c| c != '"' && c != '\\'));
        if *at >= input.len() {
            break;
        }
        let c = input[*at];
        *at += 1;
        if c == '\\' {
            if *at >= input.len() {
                value.push('\\');
                break;
            }
            value.push(input[*at]);
            *at += 1;
        } else {
            break;
        }
    }
    value
}

/// A header value split at its commas, a quoted string kept whole (Fetch's "getting, decoding,
/// and splitting").
fn split_values(value: &str) -> Vec<String> {
    let input: Vec<char> = value.chars().collect();
    let mut at = 0;
    let mut values = Vec::new();
    let mut current = String::new();
    while at < input.len() {
        current.push_str(&take_while(&input, &mut at, |c| c != '"' && c != ','));
        if at < input.len() {
            if input[at] == '"' {
                let start = at;
                quoted(&input, &mut at);
                current.extend(&input[start..at]);
                if at < input.len() {
                    continue;
                }
            } else {
                at += 1;
                values.push(current.trim_matches(['\t', ' ']).to_owned());
                current.clear();
                continue;
            }
        }
    }
    values.push(current.trim_matches(['\t', ' ']).to_owned());
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_type_parses_and_writes_as_the_standard_says() {
        let mime = Mime::parse(" Text/HTML ; Charset=\"utf-8\" ;x=;y=\"a\\\"b\"").unwrap();
        assert_eq!(mime.essence(), "text/html");
        assert_eq!(mime.param("charset"), Some("utf-8"));
        assert_eq!(mime.serialize(), "text/html;charset=utf-8;y=\"a\\\"b\"");
        assert!(Mime::parse("text").is_none());
        assert!(Mime::parse("te xt/plain").is_none());
        assert!(Mime::parse("text/").is_none());
        assert!(Mime::parse("image/svg+xml").unwrap().is_xml());
    }

    #[test]
    fn the_header_list_names_its_last_type_with_an_earlier_charset_of_the_same_essence() {
        let headers = |v: &str| vec![("Content-Type".to_owned(), v.to_owned())];
        let of = |v: &str| Mime::of_headers(&headers(v)).map(|m| m.serialize());
        assert_eq!(
            of("text/plain;charset=gbk, text/plain").as_deref(),
            Some("text/plain;charset=gbk")
        );
        assert_eq!(
            of("text/plain;charset=gbk, text/html").as_deref(),
            Some("text/html")
        );
        assert_eq!(
            of("text/html;charset=\"a,b\"").as_deref(),
            Some("text/html;charset=\"a,b\"")
        );
        assert_eq!(of("text/plain, */*").as_deref(), Some("text/plain"));
        assert_eq!(of("nonsense").as_deref(), None);
    }
}

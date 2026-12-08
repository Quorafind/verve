//! The HTTP/1.1 message parser of `http`: a head, then a body by its length, in chunks, or
//! until the connection closes.
//!
//! A client's parser can be `lenient`, as Node's `insecureHTTPParser` and as Chromium reads a
//! response: up to four bytes of junk before the status line are passed over, lines may end in a
//! bare LF, a head the connection's end cuts short is the head, a line that is no header is
//! passed over, a value is any bytes but NUL, CR and LF, and a `Content-Length` given twice the
//! same is one. A page's `fetch` reads with it.
//!
//! Header values are byte strings, as Node and the Fetch standard read them: a byte is the
//! code point of the same number.

/// A message head: a response's `status` and `reason`, or a request's `method` and `path`, with
/// its minor `version` (`1` for HTTP/1.1), its headers as byte strings, in order, and whether it
/// switches protocols.
#[derive(Debug)]
pub struct Head {
    pub method: String,
    pub path: String,
    pub status: u16,
    pub reason: String,
    pub version: u8,
    pub headers: Vec<(String, String)>,
    pub upgrade: bool,
}
/// What a step of the parser found.
pub enum Action {
    Head(Head),
    Body(Vec<u8>),
    Trailers(Vec<(String, String)>),
    End,
}
/// Where the parser is in a message: reading a head, or a body framed by a length, by chunks,
/// or by the connection's end.
pub enum Mode {
    Head,
    Length(usize),
    Size,
    Chunk(usize),
    ChunkEnd,
    Trailers,
    UntilClose,
    End,
    Upgraded,
}
/// An incremental parser: bytes go onto `buffer`, and `step` takes what they make.
pub struct Parser {
    pub buffer: Vec<u8>,
    pub mode: Mode,
    response: bool,
    pub head_request: bool,
    pub lenient: bool,
    /// The connection has ended: no more bytes will come.
    closed: bool,
}
impl Parser {
    /// A parser of responses, or of requests.
    pub fn new(response: bool) -> Self {
        Self {
            buffer: Vec::new(),
            mode: Mode::Head,
            response,
            head_request: false,
            lenient: false,
            closed: false,
        }
    }

    /// The connection has ended. A lenient response's head cut short by it is the head: answers
    /// whether there is one to step to.
    pub fn close(&mut self) -> bool {
        self.closed = true;
        let cut = self.lenient
            && self.response
            && matches!(self.mode, Mode::Head)
            && self.buffer.iter().any(|b| !b.is_ascii_whitespace());
        if cut {
            self.buffer.extend_from_slice(b"\n\n");
        }
        cut
    }
    /// The next head, body chunk (at most 64 KB), trailers or end the buffer holds, or `None` when
    /// it needs more bytes. An error is the `HPE_` code of what is wrong.
    pub fn step(&mut self) -> Result<Option<Action>, String> {
        match self.mode {
            Mode::Head => {
                let lenient = self.lenient && self.response;
                if lenient {
                    match status_line_start(&self.buffer) {
                        Some(start) => {
                            self.buffer.drain(..start);
                        }
                        None if self.buffer.len() < SLOP + 4 && !self.closed => return Ok(None),
                        None => {}
                    }
                }
                let end = if lenient {
                    lenient_end(&self.buffer)
                } else {
                    find(&self.buffer, b"\r\n\r\n").map(|end| end + 4)
                };
                let Some(end) = end else {
                    if self.buffer.len() > 16384 {
                        return Err("HPE_HEADER_OVERFLOW".into());
                    }
                    return Ok(None);
                };
                if end > 16384 {
                    return Err("HPE_HEADER_OVERFLOW".into());
                }
                let mut slots = [httparse::EMPTY_HEADER; 128];
                let (method, path, status, reason, version, headers) = if lenient {
                    let (status, reason, version, headers) = lenient_head(&self.buffer[..end])?;
                    (
                        String::new(),
                        String::new(),
                        status,
                        reason,
                        version,
                        headers,
                    )
                } else if self.response {
                    let mut parsed = httparse::Response::new(&mut slots);
                    parsed
                        .parse(&self.buffer[..end])
                        .map_err(|_| "HPE_INVALID_HEADER_TOKEN")?;
                    (
                        String::new(),
                        String::new(),
                        parsed.code.unwrap_or(0),
                        parsed.reason.unwrap_or("").to_owned(),
                        parsed.version.unwrap_or(1),
                        parsed
                            .headers
                            .iter()
                            .map(|h| (h.name.to_owned(), latin1(h.value)))
                            .collect::<Vec<_>>(),
                    )
                } else {
                    let mut parsed = httparse::Request::new(&mut slots);
                    parsed
                        .parse(&self.buffer[..end])
                        .map_err(|_| "HPE_INVALID_HEADER_TOKEN")?;
                    (
                        parsed.method.unwrap_or("").to_owned(),
                        parsed.path.unwrap_or("").to_owned(),
                        0,
                        String::new(),
                        parsed.version.unwrap_or(1),
                        parsed
                            .headers
                            .iter()
                            .map(|h| (h.name.to_owned(), latin1(h.value)))
                            .collect::<Vec<_>>(),
                    )
                };
                self.buffer.drain(..end);
                let mut lengths: Vec<&str> = headers
                    .iter()
                    .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .flat_map(|(_, v)| {
                        // Chromium takes a list of the same length as that length.
                        if lenient {
                            v.split(',').collect()
                        } else {
                            vec![v.as_str()]
                        }
                    })
                    .map(|v| if lenient { v.trim() } else { v })
                    .collect();
                if lenient {
                    lengths.dedup();
                }
                if lengths.len() > 1 {
                    return Err("HPE_UNEXPECTED_CONTENT_LENGTH".into());
                }
                let transfer = headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"))
                    .map(|(_, v)| v.to_ascii_lowercase());
                // A lenient reader goes by the chunks, as Chromium does.
                if lenient && transfer.is_some() {
                    lengths.clear();
                }
                let length = lengths
                    .first()
                    .map(|v| v.parse::<usize>().map_err(|_| "HPE_INVALID_CONTENT_LENGTH"))
                    .transpose()?;
                if transfer.is_some() && length.is_some() {
                    return Err("HPE_UNEXPECTED_CONTENT_LENGTH".into());
                }
                if transfer.as_ref().is_some_and(|v| !v.ends_with("chunked")) {
                    return Err("HPE_INVALID_TRANSFER_ENCODING".into());
                }
                let upgrade = (self.response && status == 101)
                    || (!self.response
                        && headers
                            .iter()
                            .any(|(k, _)| k.eq_ignore_ascii_case("upgrade")));
                self.mode = if upgrade {
                    Mode::Upgraded
                } else if self.response
                    && (self.head_request
                        || (100..200).contains(&status)
                        || status == 204
                        || status == 304)
                {
                    Mode::End
                } else if transfer.is_some() {
                    Mode::Size
                } else if let Some(length) = length {
                    if length == 0 {
                        Mode::End
                    } else {
                        Mode::Length(length)
                    }
                } else if self.response {
                    Mode::UntilClose
                } else {
                    Mode::End
                };
                Ok(Some(Action::Head(Head {
                    method,
                    path,
                    status,
                    reason,
                    version,
                    headers,
                    upgrade,
                })))
            }
            Mode::Length(left) => {
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                let size = left.min(self.buffer.len()).min(65536);
                let bytes = self.buffer.drain(..size).collect();
                self.mode = if size == left {
                    Mode::End
                } else {
                    Mode::Length(left - size)
                };
                Ok(Some(Action::Body(bytes)))
            }
            Mode::Size => {
                let Some(end) = find(&self.buffer, b"\r\n") else {
                    if self.buffer.len() > 8192 {
                        return Err("HPE_INVALID_CHUNK_SIZE".into());
                    }
                    return Ok(None);
                };
                let line = String::from_utf8_lossy(&self.buffer[..end]);
                let size = usize::from_str_radix(line.split(';').next().unwrap_or(""), 16)
                    .map_err(|_| "HPE_INVALID_CHUNK_SIZE")?;
                self.buffer.drain(..end + 2);
                self.mode = if size == 0 {
                    Mode::Trailers
                } else {
                    Mode::Chunk(size)
                };
                self.step()
            }
            Mode::Chunk(left) => {
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                let size = left.min(self.buffer.len()).min(65536);
                let bytes = self.buffer.drain(..size).collect();
                self.mode = if left == size {
                    Mode::ChunkEnd
                } else {
                    Mode::Chunk(left - size)
                };
                Ok(Some(Action::Body(bytes)))
            }
            Mode::ChunkEnd => {
                if self.buffer.len() < 2 {
                    return Ok(None);
                }
                if !self.buffer.starts_with(b"\r\n") {
                    return Err("HPE_INVALID_CHUNK_SIZE".into());
                }
                self.buffer.drain(..2);
                self.mode = Mode::Size;
                self.step()
            }
            Mode::Trailers => {
                if self.buffer.starts_with(b"\r\n") {
                    self.buffer.drain(..2);
                    self.mode = Mode::End;
                    return self.step();
                }
                let Some(end) = find(&self.buffer, b"\r\n\r\n") else {
                    if self.buffer.len() > 16384 {
                        return Err("HPE_HEADER_OVERFLOW".into());
                    }
                    return Ok(None);
                };
                let text = latin1(&self.buffer[..end]);
                let mut headers = Vec::new();
                for line in text.split("\r\n") {
                    let Some((name, value)) = line.split_once(':') else {
                        return Err("HPE_INVALID_HEADER_TOKEN".into());
                    };
                    headers.push((name.to_owned(), value.trim().to_owned()));
                }
                self.buffer.drain(..end + 4);
                self.mode = Mode::End;
                Ok(Some(Action::Trailers(headers)))
            }
            Mode::UntilClose => {
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                let size = self.buffer.len().min(65536);
                Ok(Some(Action::Body(self.buffer.drain(..size).collect())))
            }
            Mode::End => {
                self.mode = Mode::Head;
                Ok(Some(Action::End))
            }
            Mode::Upgraded => Ok(None),
        }
    }
}
fn find(bytes: &[u8], pattern: &[u8]) -> Option<usize> {
    bytes.windows(pattern.len()).position(|v| v == pattern)
}

/// Bytes as a byte string: each byte the code point of the same number.
fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// How many bytes of junk a lenient parser passes over before a status line, as Chromium does: a
/// server that wrote a body after a `304`, or one line end too many after a body, leaves them at
/// the front of the next response on a kept connection.
const SLOP: usize = 4;

/// Where a response's status line starts, if it starts within [`SLOP`] bytes of junk.
fn status_line_start(bytes: &[u8]) -> Option<usize> {
    let last = bytes.len().checked_sub(4)?.min(SLOP);
    (0..=last).find(|&at| bytes[at..at + 4].eq_ignore_ascii_case(b"HTTP"))
}

/// Where a head ends whose lines may end in a bare LF: just after its first empty line.
fn lenient_end(bytes: &[u8]) -> Option<usize> {
    let mut at = 0;
    while let Some(line) = bytes[at..].iter().position(|&b| b == b'\n') {
        let start = at;
        at += line + 1;
        if bytes[start..at - 1].iter().all(|&b| b == b'\r') && start > 0 {
            return Some(at);
        }
    }
    None
}

/// The parts of a lenient head: status, reason, minor version and headers.
type LenientHead = (u16, String, u8, Vec<(String, String)>);

/// A response's head, read as Chromium reads one: its status, reason, minor version and
/// headers.
fn lenient_head(bytes: &[u8]) -> Result<LenientHead, String> {
    let text = latin1(bytes);
    let mut lines = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    let status_line = lines.next().unwrap_or_default();
    let rest = status_line
        .strip_prefix("HTTP/")
        .ok_or("HPE_INVALID_CONSTANT")?;
    let (version, rest) = rest.split_once(' ').unwrap_or((rest, ""));
    let minor = match version {
        "1.0" | "0.9" => 0,
        _ => 1,
    };
    let rest = rest.trim_start_matches(' ');
    let (code, reason) = rest.split_once(' ').unwrap_or((rest, ""));
    let status = code
        .parse::<u16>()
        .ok()
        .filter(|code| (100..1000).contains(code))
        .ok_or("HPE_INVALID_STATUS")?;
    let mut headers: Vec<(String, String)> = Vec::new();
    let lws = [' ', '\t'];
    for line in lines.take_while(|line| !line.is_empty()) {
        if line.contains(['\0', '\r']) {
            return Err("HPE_INVALID_HEADER_TOKEN".into());
        }
        if line.starts_with(lws) {
            // A folded line goes on with the value before it.
            if let Some((_, value)) = headers.last_mut() {
                value.push(' ');
                value.push_str(line.trim_matches(lws));
            }
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim_end_matches(lws);
        if name.is_empty() || name.contains(lws) {
            continue;
        }
        headers.push((name.to_owned(), value.trim_matches(lws).to_owned()));
    }
    Ok((status, reason.to_owned(), minor, headers))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parser_streams_chunked_and_trailers() {
        let mut p = Parser::new(true);
        p.buffer.extend_from_slice(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-A: one\r\nX-A: two\r\n\r\n5\r\nhello\r\n0\r\nX-End: yes\r\n\r\n");
        assert!(matches!(p.step().unwrap(), Some(Action::Head(_))));
        assert!(matches!(p.step().unwrap(),Some(Action::Body(v)) if v==b"hello"));
        assert!(matches!(p.step().unwrap(), Some(Action::Trailers(_))));
        assert!(matches!(p.step().unwrap(), Some(Action::End)));
    }
    #[test]
    fn a_lenient_parser_reads_a_head_as_chromium_does() {
        let mut p = Parser::new(true);
        p.lenient = true;
        p.buffer.extend_from_slice(
            b"HTTP/1.1 200 YAY\nfoo-TEST: 1\nheya: , \x0b\x0c, 1\nno colon\nLen: \xe2\x80\xa6\nContent-Length: 2, 2\n\nhi",
        );
        let Some(Action::Head(head)) = p.step().unwrap() else {
            panic!("a head");
        };
        assert_eq!(head.status, 200);
        assert_eq!(
            head.headers,
            [
                ("foo-TEST".to_owned(), "1".to_owned()),
                ("heya".to_owned(), ", \u{b}\u{c}, 1".to_owned()),
                ("Len".to_owned(), "\u{e2}\u{80}\u{a6}".to_owned()),
                ("Content-Length".to_owned(), "2, 2".to_owned()),
            ]
        );
        assert!(matches!(p.step().unwrap(), Some(Action::Body(v)) if v == b"hi"));
        assert!(matches!(p.step().unwrap(), Some(Action::End)));
    }

    #[test]
    fn a_lenient_parser_passes_over_four_bytes_of_junk_before_the_status_line() {
        for junk in [&b"TEST"[..], b"\r\n", b"\r\n\r\n"] {
            let mut p = Parser::new(true);
            p.lenient = true;
            // The junk may come alone, the head after it.
            p.buffer.extend_from_slice(junk);
            assert!(p.step().unwrap().is_none());
            p.buffer
                .extend_from_slice(b"HTTP/1.1 399 X\r\nContent-Length: 2\r\n\r\nhi");
            let Some(Action::Head(head)) = p.step().unwrap() else {
                panic!("a head after {junk:?}");
            };
            assert_eq!(head.status, 399);
            assert!(matches!(p.step().unwrap(), Some(Action::Body(v)) if v == b"hi"));
        }
        let mut five = Parser::new(true);
        five.lenient = true;
        five.buffer
            .extend_from_slice(b"TESTSHTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        assert!(five.step().is_err(), "five bytes are too many");
        let mut strict = Parser::new(true);
        strict
            .buffer
            .extend_from_slice(b"TESTHTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        assert!(
            strict.step().is_err(),
            "a strict parser passes over nothing"
        );
    }

    #[test]
    fn a_head_the_connection_cuts_short_is_the_head_when_lenient() {
        let mut p = Parser::new(true);
        p.lenient = true;
        p.buffer
            .extend_from_slice(b"HTTP/1.0 200 NANA\nCONTENT-LENGTH:  0\n");
        assert!(p.step().unwrap().is_none());
        assert!(p.close());
        assert!(matches!(p.step().unwrap(), Some(Action::Head(h)) if h.version == 0));
        assert!(matches!(p.step().unwrap(), Some(Action::End)));
        let mut strict = Parser::new(true);
        strict
            .buffer
            .extend_from_slice(b"HTTP/1.1 200 OK\nA: b\n\n");
        assert!(strict.step().unwrap().is_none());
        assert!(!strict.close());
        let mut nul = Parser::new(true);
        nul.lenient = true;
        nul.buffer
            .extend_from_slice(b"HTTP/1.1 200 OK\nA: b\0c\n\n");
        assert!(nul.step().is_err());
    }

    #[test]
    fn parser_rejects_ambiguous_framing() {
        let mut p = Parser::new(false);
        p.buffer.extend_from_slice(
            b"POST / HTTP/1.1\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n",
        );
        assert!(p.step().is_err());
    }
}

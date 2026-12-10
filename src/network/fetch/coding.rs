//! The `content-encoding` of a response undone on the way, chunk by chunk: `gzip`, `deflate`
//! (zlib-wrapped or raw) and `br`, the last coding applied undone first.

use std::io::Write;

/// Joins wire `content-encoding` header values before CORS header filtering strips them.
pub(super) fn content_encodings(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

/// One coding undone, chunk by chunk.
pub(super) enum Decoder {
    Gzip(flate2::write::MultiGzDecoder<Vec<u8>>),
    Zlib(flate2::write::ZlibDecoder<Vec<u8>>),
    Raw(flate2::write::DeflateDecoder<Vec<u8>>),
    /// `deflate` before its first two bytes say which: servers send both zlib-wrapped and raw
    /// deflate under that name, and undici reads both.
    Deflate(Vec<u8>),
    Brotli(Box<brotli::DecompressorWriter<Vec<u8>>>),
}

impl Decoder {
    /// The decoders for a `content-encoding` value, the last coding applied first undone. An
    /// unknown coding leaves the body as it came, as undici does.
    pub(super) fn chain(value: &str) -> Vec<Decoder> {
        let mut decoders = Vec::new();
        for coding in value.split(',').rev() {
            match coding.trim().to_ascii_lowercase().as_str() {
                "gzip" | "x-gzip" => decoders.push(Decoder::Gzip(
                    flate2::write::MultiGzDecoder::new(Vec::new()),
                )),
                "deflate" => decoders.push(Decoder::Deflate(Vec::new())),
                "br" => decoders.push(Decoder::Brotli(Box::new(brotli::DecompressorWriter::new(
                    Vec::new(),
                    4096,
                )))),
                "" | "identity" => {}
                _ => return Vec::new(),
            }
        }
        decoders
    }

    /// `bytes` through every decoder in turn; `last` finishes them.
    pub(super) fn run(chain: &mut [Decoder], bytes: &[u8], last: bool) -> std::io::Result<Vec<u8>> {
        let mut bytes = bytes.to_vec();
        for decoder in chain {
            bytes = decoder.write(&bytes)?;
            if last {
                bytes.extend(decoder.finish()?);
            }
        }
        Ok(bytes)
    }

    fn write(&mut self, bytes: &[u8]) -> std::io::Result<Vec<u8>> {
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        match self {
            Decoder::Deflate(seen) => {
                seen.extend_from_slice(bytes);
                if seen.len() < 2 {
                    return Ok(Vec::new());
                }
                let header = (u16::from(seen[0]) << 8) | u16::from(seen[1]);
                let zlib = seen[0] & 0x0f == 8 && header % 31 == 0;
                let seen = std::mem::take(seen);
                *self = if zlib {
                    Decoder::Zlib(flate2::write::ZlibDecoder::new(Vec::new()))
                } else {
                    Decoder::Raw(flate2::write::DeflateDecoder::new(Vec::new()))
                };
                self.write(&seen)
            }
            Decoder::Gzip(d) => {
                d.write_all(bytes)?;
                d.flush()?;
                Ok(std::mem::take(d.get_mut()))
            }
            Decoder::Zlib(d) => {
                d.write_all(bytes)?;
                d.flush()?;
                Ok(std::mem::take(d.get_mut()))
            }
            Decoder::Raw(d) => {
                d.write_all(bytes)?;
                d.flush()?;
                Ok(std::mem::take(d.get_mut()))
            }
            Decoder::Brotli(d) => {
                d.write_all(bytes)?;
                d.flush()?;
                Ok(std::mem::take(d.get_mut()))
            }
        }
    }

    fn finish(&mut self) -> std::io::Result<Vec<u8>> {
        match self {
            Decoder::Deflate(seen) if seen.is_empty() => Ok(Vec::new()),
            Decoder::Deflate(_) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "truncated deflate body",
            )),
            Decoder::Gzip(d) => {
                d.try_finish()?;
                Ok(std::mem::take(d.get_mut()))
            }
            Decoder::Zlib(d) => {
                d.try_finish()?;
                Ok(std::mem::take(d.get_mut()))
            }
            Decoder::Raw(d) => {
                d.try_finish()?;
                Ok(std::mem::take(d.get_mut()))
            }
            Decoder::Brotli(d) => {
                d.close()?;
                Ok(std::mem::take(d.get_mut()))
            }
        }
    }
}

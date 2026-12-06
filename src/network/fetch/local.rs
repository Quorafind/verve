//! The addresses `fetch` answers without a network, as the Fetch standard's scheme fetch does:
//! `data:` (its type, its bytes) and `blob:` (the blob's type and bytes, or the one byte range
//! a `Range` header asks for, `206 Partial Content`). Any other scheme but `http(s)` is a network
//! error.

use boa_engine::{Context, JsResult, builtins::promise::ResolvingFunctions};
use std::rc::Rc;

use super::{fetch_failed, plain_error};
use crate::browser_net::{BrowserNet, NetError, gate};
use crate::fetch::{Fetched, FetchedBody};
use crate::streams::{reject, resolve};

/// A local answer: its status, reason, headers and bytes.
type Local = (u16, &'static str, Vec<(String, String)>, Vec<u8>);

/// Answers a `data:` or `blob:` address, and rejects any scheme but `http(s)`, without a network;
/// `false` when the address is for the network.
pub(super) fn answered_without_network(
    (method, headers): (&str, &[(String, String)]),
    url: &url::Url,
    net: Option<&Rc<dyn BrowserNet>>,
    resolvers: &ResolvingFunctions,
    cx: &mut Context,
) -> JsResult<bool> {
    match url.scheme() {
        "http" | "https" => return Ok(false),
        "data" => {
            // Only its type, as the standard's data: URL fetch answers.
            // Only its type, and no body for `HEAD`, as Chromium answers.
            let head = method == "HEAD";
            let local = crate::encoding::data_url(url).map(|(kind, bytes)| {
                let bytes = if head { Vec::new() } else { bytes };
                (200, "OK", vec![("content-type".into(), kind)], bytes)
            });
            answer(local, url, resolvers, cx)?;
        }
        "blob" => {
            let found = (method == "GET")
                .then(|| {
                    let bytes = crate::shared(cx)
                        .blobs
                        .borrow()
                        .get(url.as_str())
                        .cloned()?;
                    let shared = crate::shared(cx);
                    let kind = shared.blob_types.borrow().get(url.as_str()).cloned();
                    Some((kind.unwrap_or_default(), bytes))
                })
                .flatten()
                .ok_or_else(|| "invalid method or blob URL not found".to_owned());
            let range = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("range"))
                .map(|(_, value)| value.as_str());
            answer(
                found.and_then(|blob| blob_answer(blob, range)),
                url,
                resolvers,
                cx,
            )?;
        }
        scheme => {
            let cause = plain_error(cx, &format!("unknown scheme '{scheme}:'"), None);
            let reason = match net {
                Some(net) => {
                    let error = NetError::from_code(-302);
                    gate::failure(cx, net.failure_style(), cause, &error)
                }
                None => fetch_failed(cx, cause),
            };
            reject(resolvers, reason, cx);
        }
    }
    Ok(true)
}

/// A blob's answer: whole, or the byte range `range` asks for.
fn blob_answer((kind, bytes): (String, Vec<u8>), range: Option<&str>) -> Result<Local, String> {
    let full = bytes.len() as u64;
    let Some(range) = range else {
        let headers = vec![
            ("content-length".to_owned(), full.to_string()),
            ("content-type".to_owned(), kind),
        ];
        return Ok((200, "OK", headers, bytes));
    };
    let invalid = || "invalid range for a blob URL".to_owned();
    let (start, end) = single_byte_range(range).ok_or_else(invalid)?;
    let (start, end) = match start {
        // The last `end` bytes.
        None => {
            let end = end.unwrap_or_default();
            (full.saturating_sub(end), full.saturating_sub(1))
        }
        Some(start) if start >= full => return Err(invalid()),
        Some(start) => (start, end.map_or(full - 1, |end| end.min(full - 1))),
    };
    if full == 0 || start > end {
        return Err(invalid());
    }
    let slice = bytes[start as usize..=end as usize].to_vec();
    let headers = vec![
        ("content-length".to_owned(), slice.len().to_string()),
        ("content-type".to_owned(), kind),
        (
            "content-range".to_owned(),
            format!("bytes {start}-{end}/{full}"),
        ),
    ];
    Ok((206, "Partial Content", headers, slice))
}

/// The number `text` starts with, if it does (a huge one as `u64::MAX`), and what follows.
fn digits(text: &str) -> (Option<u64>, &str) {
    let count = text.bytes().take_while(u8::is_ascii_digit).count();
    let number = (count > 0).then(|| text[..count].parse::<u64>().unwrap_or(u64::MAX));
    (number, &text[count..])
}

/// The standard's single byte range of a `Range` value, white space allowed: its start and
/// end, either of which may be missing but not both.
fn single_byte_range(value: &str) -> Option<(Option<u64>, Option<u64>)> {
    let blank = |c: char| c == ' ' || c == '\t';
    let at = value
        .find(|c: char| blank(c) || c == '=')
        .unwrap_or(value.len());
    let (prefix, rest) = value.split_at(at);
    if prefix != "bytes" {
        return None;
    }
    let rest = rest.trim_start_matches(blank).strip_prefix('=')?;
    let (start, rest) = digits(rest.trim_start_matches(blank));
    let rest = rest.trim_start_matches(blank).strip_prefix('-')?;
    let (end, rest) = digits(rest.trim_start_matches(blank));
    if !rest.is_empty() || (start.is_none() && end.is_none()) {
        return None;
    }
    if let (Some(start), Some(end)) = (start, end)
        && start > end
    {
        return None;
    }
    Some((start, end))
}

/// A `data:` or `blob:` address answered, or why it cannot be.
fn answer(
    local: Result<Local, String>,
    url: &url::Url,
    resolvers: &ResolvingFunctions,
    cx: &mut Context,
) -> JsResult<()> {
    match local {
        Ok((status, reason, headers, bytes)) => {
            let response = crate::fetch::fetched_response(
                Fetched {
                    kind: "basic",
                    status,
                    status_text: reason.into(),
                    headers,
                    url: url.as_str().to_owned(),
                    redirected: false,
                    body: Some(FetchedBody::Bytes(bytes)),
                },
                cx,
            )?;
            resolve(resolvers, response.into(), cx);
        }
        Err(message) => {
            let cause = plain_error(cx, &message, None);
            let reason = fetch_failed(cx, cause);
            reject(resolvers, reason, cx);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_is_read_as_the_standard_reads_one() {
        assert_eq!(single_byte_range("bytes=9-21"), Some((Some(9), Some(21))));
        assert_eq!(single_byte_range("bytes \t =\t 6-"), Some((Some(6), None)));
        assert_eq!(single_byte_range("bytes=-\t 5"), Some((None, Some(5))));
        assert_eq!(single_byte_range("bytes=5 - 10"), Some((Some(5), Some(10))));
        for bad in [
            "",
            "byte=0-",
            "bytes",
            "bytes\t \t",
            "bytes=0-5,15-",
            "bytes=0-5,",
            "bytes=-",
            "bytes=10-5",
            "bytes=x-5",
            "bytes=5",
            "bytes=5-x",
            "bytes 5-",
            "5-",
        ] {
            assert_eq!(single_byte_range(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_blob_answers_the_range_it_has() {
        let blob = |text: &str| ("text/plain".to_owned(), text.as_bytes().to_vec());
        let (status, _, headers, bytes) =
            blob_answer(blob("Range with no start"), Some("bytes=-8")).unwrap();
        assert_eq!((status, bytes.as_slice()), (206, b"no start".as_slice()));
        assert_eq!(headers[2].1, "bytes 11-18/19");
        let (_, _, headers, bytes) =
            blob_answer(blob("Not much here"), Some("bytes=4-100000000000")).unwrap();
        assert_eq!(
            (bytes.as_slice(), headers[2].1.as_str()),
            (b"much here".as_slice(), "bytes 4-12/13")
        );
        assert!(blob_answer(blob("Not much here"), Some("bytes=13-")).is_err());
        let (status, _, headers, _) = blob_answer(blob("whole"), None).unwrap();
        assert_eq!((status, headers.len()), (200, 2));
    }
}

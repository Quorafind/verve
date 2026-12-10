//! What a page reads of the response: its headers, its text decoded as the standard says, and
//! the object `responseType` asks for.

use boa_engine::heap::HeapVal;
use boa_engine::object::builtins::{JsArrayBuffer, JsUint8Array};
use boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use encoding_rs::{Encoding, UTF_8};
use verve::native::{self, arg, js_text};

use super::{Mime, ResponseType, State, Xhr, byte_string, data_of, invalid_state, with};
use crate::bind::set;

// ─── Headers ────────────────────────────────────────────────────────────────────────────────

/// The response's headers, each name once (lower-cased, its values joined with `, `), in the
/// order of their names upper-cased (the standard's "legacy-uppercased-byte less than").
fn combined(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut list: Vec<(String, String)> = Vec::new();
    for (name, value) in headers {
        let name = name.to_ascii_lowercase();
        match list.iter_mut().find(|(n, _)| *n == name) {
            Some((_, kept)) => {
                kept.push_str(", ");
                kept.push_str(value);
            }
            None => list.push((name, value.clone())),
        }
    }
    list.sort_by(|(a, _), (b, _)| a.to_ascii_uppercase().cmp(&b.to_ascii_uppercase()));
    list
}

pub(super) fn get_all_response_headers(
    this: &JsValue,
    _: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    let text: String = with(&data, |x| {
        combined(&x.response.headers)
            .into_iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect()
    });
    Ok(js_text(&text))
}

pub(super) fn get_response_header(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    super::required(args, 1, "getResponseHeader")?;
    let name = byte_string(&arg(args, 0), "getResponseHeader", cx)?;
    let value = with(&data, |x| {
        combined(&x.response.headers)
            .into_iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(&name))
            .map(|(_, v)| v)
    });
    Ok(value.map_or(JsValue::null(), |v| js_text(&v)))
}

// ─── Types and encodings ────────────────────────────────────────────────────────────────────

/// The standard's "get a response MIME type": `text/xml` when the response names none.
fn response_mime(x: &Xhr) -> Mime {
    Mime::of_headers(&x.response.headers)
        .unwrap_or_else(|| Mime::parse("text/xml").expect("a MIME type"))
}

/// The standard's "get a final MIME type": the override, else the response's.
fn final_mime(x: &Xhr) -> Mime {
    x.override_mime.clone().unwrap_or_else(|| response_mime(x))
}

/// The standard's "get a final encoding": the override's charset, else the response's.
fn final_encoding(x: &Xhr) -> Option<&'static Encoding> {
    let response = response_mime(x);
    let label = x
        .override_mime
        .as_ref()
        .and_then(|m| m.param("charset"))
        .or_else(|| response.param("charset"))?;
    Encoding::for_label(label.as_bytes())
}

/// The standard's "get a text response": the received bytes decoded by their byte order mark,
/// else the final encoding, else (an XML response read as text) its declaration, else UTF-8.
fn text_response(x: &Xhr) -> String {
    if !x.response.body {
        return String::new();
    }
    let mut charset = final_encoding(x);
    if x.response_type == ResponseType::Empty && charset.is_none() && final_mime(x).is_xml() {
        charset = crate::charset::xml_declared(&x.received);
    }
    charset.unwrap_or(UTF_8).decode(&x.received).0.into_owned()
}

// ─── The response ───────────────────────────────────────────────────────────────────────────

pub(super) fn response_text(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    let (kind, state) = with(&data, |x| (x.response_type, x.state));
    if !matches!(kind, ResponseType::Empty | ResponseType::Text) {
        return Err(invalid_state(
            cx,
            &format!(
                "Failed to read the 'responseText' property from 'XMLHttpRequest': The value is only accessible if the object's 'responseType' is '' or 'text' (was '{}').",
                kind.name()
            ),
        ));
    }
    if !matches!(state, State::Loading | State::Done) {
        return Ok(js_text(""));
    }
    Ok(js_text(&with(&data, |x| text_response(x))))
}

pub(super) fn response_xml(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    let (kind, state) = with(&data, |x| (x.response_type, x.state));
    if !matches!(kind, ResponseType::Empty | ResponseType::Document) {
        return Err(invalid_state(
            cx,
            &format!(
                "Failed to read the 'responseXML' property from 'XMLHttpRequest': The value is only accessible if the object's 'responseType' is '' or 'document' (was '{}').",
                kind.name()
            ),
        ));
    }
    if state != State::Done {
        return Ok(JsValue::null());
    }
    document_response(&data, cx)
}

pub(super) fn response(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    let (kind, state) = with(&data, |x| (x.response_type, x.state));
    if matches!(kind, ResponseType::Empty | ResponseType::Text) {
        if !matches!(state, State::Loading | State::Done) {
            return Ok(js_text(""));
        }
        return Ok(js_text(&with(&data, |x| text_response(x))));
    }
    if state != State::Done {
        return Ok(JsValue::null());
    }
    let (kept, failed) = with(&data, |x| (x.object.to_js_value(), x.object_failed));
    if failed {
        return Ok(JsValue::null());
    }
    if !kept.is_undefined() {
        return Ok(kept);
    }
    let made = match kind {
        ResponseType::ArrayBuffer => {
            let block = with(&data, |x| {
                boa_engine::object::builtins::AlignedVec::from_iter(64, x.received.iter().copied())
            });
            match JsArrayBuffer::from_byte_block(block, cx) {
                Ok(buffer) => buffer.into(),
                Err(_) => {
                    with(&data, |x| x.object_failed = true);
                    return Ok(JsValue::null());
                }
            }
        }
        ResponseType::Blob => {
            let (bytes, mime) = with(&data, |x| {
                (x.received.take_vec(), final_mime(x).serialize())
            });
            let array = JsUint8Array::from_iter(bytes, cx)?;
            let parts = native::array(cx, vec![array.into()]);
            let blob = native::construct_global(cx, "Blob", &[parts])?;
            // The final MIME type as it is: `new Blob` would lower-case it.
            set(&blob, "type", js_text(&mime), cx)?;
            blob.into()
        }
        ResponseType::Document => return document_response(&data, cx),
        ResponseType::Json => {
            let Some(text) = with(&data, |x| {
                x.response
                    .body
                    .then(|| UTF_8.decode_with_bom_removal(&x.received).0.into_owned())
            }) else {
                return Ok(JsValue::null());
            };
            let json = cx.intrinsics().objects().json();
            let parse = json.get(js_string!("parse"), cx)?;
            match verve::call(cx, &parse, &json.into(), &[js_text(&text)]) {
                Ok(value) => value,
                Err(_) => return Ok(JsValue::null()),
            }
        }
        ResponseType::Empty | ResponseType::Text => unreachable!("answered above"),
    };
    with(&data, |x| {
        x.object = HeapVal::from_js_value(made.clone());
        // The response object is now cached for all subsequent `.response` reads (and `responseType`
        // cannot change once DONE), so release the raw byte buffer immediately.
        x.received.clear();
    });
    Ok(made)
}

/// The standard's "set a document response", and what it set: an HTML document for an HTML
/// type asked as `document`, an XML one for an XML type, else `null`.
fn document_response(data: &JsObject, cx: &mut Context) -> JsResult<JsValue> {
    let kept = with(data, |x| x.object.to_js_value());
    if !kept.is_undefined() {
        return Ok(kept);
    }
    let made = with(data, |x| {
        if !x.response.body {
            return None;
        }
        let mime = final_mime(x);
        if !mime.is_html() && !mime.is_xml() {
            return None;
        }
        if x.response_type == ResponseType::Empty && mime.is_html() {
            return None;
        }
        let essence = mime.essence();
        let response_url = (!x.response.url.is_empty())
            .then(|| url::Url::parse(&x.response.url).ok())
            .flatten();
        let last_modified = x
            .response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("last-modified"))
            .and_then(|(_, value)| crate::cookies::parse_http_date(value))
            .map(|secs| secs as f64 * 1000.0);
        Some((
            essence,
            response_url,
            last_modified,
            if mime.is_html() {
                let charset = final_encoding(x)
                    .or_else(|| crate::charset::prescan_bytes(&x.received))
                    .unwrap_or(UTF_8);
                (true, charset.decode(&x.received).0.into_owned(), charset)
            } else {
                let charset = final_encoding(x)
                    .or_else(|| crate::charset::xml_declared(&x.received))
                    .unwrap_or(UTF_8);
                (false, charset.decode(&x.received).0.into_owned(), UTF_8)
            },
        ))
    });
    let Some((essence, response_url, last_modified, (html, text, charset))) = made else {
        return Ok(JsValue::null());
    };
    // What the XML parser refuses (not well-formed, namespaces amiss) makes no document.
    let read = super::super::node::with_dom(cx, |dom| {
        let read = if html {
            let (doc, ..) = dom.create_html_document();
            crate::html::parse_document(dom, doc, &text);
            Some((doc, Vec::new()))
        } else {
            crate::xml::read(dom, &text, &essence)
                .ok()
                .map(|read| (read.doc, read.templates))
        };
        if let Some((doc, _)) = read {
            dom.set_document_encoding(doc, charset);
        }
        read
    });
    let Some((doc, templates)) = read else {
        return Ok(JsValue::null());
    };
    {
        let state = crate::state::shared(cx);
        let mut state = state.borrow_mut();
        if let Some(url) = response_url {
            state.load.frames.move_to(doc, url);
        }
        if let Some(ms) = last_modified {
            state.last_modified.insert(doc, ms);
        }
    }
    for template in templates {
        super::super::template::template_target(cx, template);
    }
    let made = super::super::node::wrap(cx, doc);
    with(data, |x| x.object = HeapVal::from_js_value(made.clone()));
    Ok(made)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_are_combined_lower_cased_and_sorted_by_their_upper_case() {
        let list = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect()
        };
        let headers = list(&[("X-B", "1"), ("a_b", "2"), ("ab", "3"), ("x-b", "4")]);
        assert_eq!(
            combined(&headers),
            list(&[("ab", "3"), ("a_b", "2"), ("x-b", "1, 4")])
        );
    }

    #[test]
    fn an_xml_declaration_names_its_encoding() {
        assert_eq!(
            crate::charset::xml_declared(b"<?xml version='1.0' encoding='windows-1252'?><x/>"),
            Some(encoding_rs::WINDOWS_1252)
        );
        assert_eq!(crate::charset::xml_declared(b"<x/>"), None);
    }
}

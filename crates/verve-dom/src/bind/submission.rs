//! HTML's form submission: whether a form may go, where it goes and what it takes along.
//!
//! The entries are the form's `FormData` (`form_data.rs`). A form sent with `GET` goes as a
//! navigation with them in the address; one sent with `POST` takes them as the body of its
//! request, in the encoding its `enctype` names.

use std::borrow::Cow;

use boa_engine::{Context, JsResult, JsValue};
use encoding_rs::{Encoding, UTF_8};
use url::{Url, form_urlencoded};
use verve::browser_net::RequestSource;
use verve::native::{self, js_text, text_of};

use super::node::{read_dom, wrap};
use super::window::{Place, may_leave, navigation_source, place_of};
use super::{call_method, form_data, validation};
use crate::dom::NodeId;
use crate::request::{FormBody, Request};
use crate::state::shared;

/// Submits `form` as its button (or `requestSubmit()`) does: its fields are checked unless it
/// says not to, its `submit` event may prevent it, and then it goes.
pub(crate) fn submit(
    context: &mut Context,
    form: NodeId,
    submitter: Option<NodeId>,
) -> JsResult<()> {
    if form_data::constructing(context, form) {
        return Ok(());
    }
    let unchecked = read_dom(context, |dom| {
        dom.get_attr(form, "novalidate").is_some()
            || submitter.is_some_and(|button| dom.get_attr(button, "formnovalidate").is_some())
    });
    if !unchecked && !validation::report_form(context, form)? {
        return Ok(());
    }
    let wrapped = submitter.map_or(JsValue::null(), |button| wrap(context, button));
    let allowed = super::events::fire_at(
        context,
        form,
        "SubmitEvent",
        "submit",
        &[("submitter", wrapped)],
        false,
    )?;
    if allowed {
        send(context, form, submitter)?;
    }
    Ok(())
}

/// What the form and its submitter say of the submission; the submitter's word goes first.
struct Plan {
    method: String,
    action: String,
    enctype: String,
    target: Option<String>,
}

fn plan(dom: &crate::Dom, form: NodeId, submitter: Option<NodeId>) -> Plan {
    let said = |own: &str, of_form: &str| {
        submitter
            .and_then(|button| dom.get_attr(button, own))
            .or_else(|| dom.get_attr(form, of_form))
    };
    let keyword = |own: &str, of_form: &str| {
        let value = said(own, of_form).unwrap_or_default();
        value.trim_ascii().to_ascii_lowercase()
    };
    Plan {
        method: keyword("formmethod", "method"),
        action: said("formaction", "action").unwrap_or_default(),
        enctype: keyword("formenctype", "enctype"),
        target: said("formtarget", "target"),
    }
}

/// Sends `form` without asking its listeners or checking its fields, as `form.submit()` does.
pub(crate) fn send(context: &mut Context, form: NodeId, submitter: Option<NodeId>) -> JsResult<()> {
    // A form constructing its entry list (from its `formdata` event) submits nothing.
    if form_data::constructing(context, form) {
        return Ok(());
    }
    if !read_dom(context, |dom| dom.is_connected(form)) {
        let said = "Form submission canceled because the form is not connected";
        verve::console_line(context, verve::Level::Warn, said.to_owned());
        return Ok(());
    }
    let mut plan = read_dom(context, |dom| plan(dom, form, submitter));
    if plan.method == "dialog" {
        return close_dialog(context, form, submitter);
    }
    let Some(entries) = form_data::navigation_entries(context, form, submitter)? else {
        return Ok(());
    };
    let action = {
        let state = shared(context);
        let state = state.borrow();
        let doc = state.dom.node_document(form);
        if plan.action.trim_ascii().is_empty() {
            plan.action = state.document_url(doc).into();
        }
        let parsed = state.parse_url_for(form, plan.action.trim_ascii());
        if state.sandboxed(doc, "allow-forms") {
            drop(state);
            let said = format!(
                "Blocked form submission to '{}' because the form's frame is sandboxed and the \
                 'allow-forms' permission is not set.",
                plan.action
            );
            verve::console_line(context, verve::Level::Error, said);
            return Ok(());
        }
        parsed
    };
    let Ok(mut action) = action else {
        return Ok(());
    };
    // The addresses of other programs and of scripts are not a form's to go to.
    if !matches!(action.scheme(), "http" | "https") && !crate::load::navigable(context, &action) {
        return Ok(());
    }
    let encoding = encoding_of(context, form);
    let body = if plan.method == "post" {
        Some(body(context, &plan.enctype, encoding, &entries)?)
    } else {
        let query = urlencoded(&texts(context, &entries)?, encoding);
        action.set_query(Some(&query));
        None
    };
    go(context, form, action, plan.target.as_deref(), body)
}

/// Sends the form's document, the frame or the window its `target` names to `url`.
fn go(
    context: &mut Context,
    form: NodeId,
    url: Url,
    target: Option<&str>,
    body: Option<FormBody>,
) -> JsResult<()> {
    let source = navigation_source(context, form, false);
    let place = place_of(&shared(context).borrow(), form, target);
    match place {
        Place::Frame(iframe) => {
            let activated = source.user_activated;
            crate::load::frame_go_from(context, iframe, url, form, activated, body);
        }
        Place::RemoteTop => {
            super::window::navigate_remote_top(context, &url, source.user_activated);
        }
        Place::Window if !may_leave(context, form, &url, source.user_activated) => {}
        Place::Window => match body {
            None => super::window::navigate_window(context, &url, false, source)?,
            Some(body) => post(context, url, None, source, body),
        },
        Place::Elsewhere(name) => match body {
            None => super::window::open_window(context, url.as_str(), name, source),
            Some(body) => post(context, url, Some(name), source, body),
        },
    }
    Ok(())
}

fn post(
    context: &Context,
    url: Url,
    window: Option<String>,
    source: RequestSource,
    body: FormBody,
) {
    let request = Request::Submit {
        url: url.into(),
        window,
        body,
    };
    let state = shared(context);
    let mut state = state.borrow_mut();
    state.requests.push_from(request, source);
    state.touch();
}

/// `method=dialog`: the dialog around the form closes, with its button's value for an answer.
fn close_dialog(context: &mut Context, form: NodeId, submitter: Option<NodeId>) -> JsResult<()> {
    let (dialog, value) = read_dom(context, |dom| {
        let mut at = dom.parent(form);
        while let Some(id) = at {
            if dom.tag_is(id, "dialog") {
                break;
            }
            at = dom.parent(id);
        }
        let open = at.filter(|&id| dom.get_attr(id, "open").is_some());
        (open, submitter.and_then(|b| dom.get_attr(b, "value")))
    });
    let Some(dialog) = dialog else {
        return Ok(());
    };
    let dialog = wrap(context, dialog);
    let answer: Vec<JsValue> = value.iter().map(|value| js_text(value)).collect();
    call_method(&dialog, "close", &answer, context)?;
    Ok(())
}

/// The encoding a form's entries go in: the first its `accept-charset` names that there is, else
/// its document's.
fn encoding_of(context: &Context, form: NodeId) -> &'static Encoding {
    let (accepted, own) = read_dom(context, |dom| {
        (
            dom.get_attr(form, "accept-charset"),
            dom.document_encoding(dom.node_document(form)),
        )
    });
    accepted
        .iter()
        .flat_map(|labels| labels.split_ascii_whitespace())
        .find_map(crate::charset::labelled)
        .unwrap_or(own)
        .output_encoding()
}

/// The entries as text: a file goes by its name.
fn texts(context: &mut Context, entries: &[(JsValue, JsValue)]) -> JsResult<Vec<(String, String)>> {
    let mut out = Vec::with_capacity(entries.len());
    for (name, value) in entries {
        let name = text_of(name, context)?;
        let value = if value.is_object() {
            let named = native::get(value, "name", context)?;
            text_of(&named, context)?
        } else {
            text_of(value, context)?
        };
        out.push((with_crlf(&name), with_crlf(&value)));
    }
    Ok(out)
}

/// Every line break as CRLF.
fn with_crlf(text: &str) -> String {
    if !text.contains(['\r', '\n']) {
        return text.to_owned();
    }
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}

fn urlencoded(entries: &[(String, String)], encoding: &'static Encoding) -> String {
    let mut out = form_urlencoded::Serializer::new(String::new());
    // A character the encoding lacks goes as its number, `&#…;`.
    let encode: &dyn Fn(&str) -> Cow<'_, [u8]> = &|text| encoding.encode(text).0;
    if encoding != UTF_8 {
        out.encoding_override(Some(encode));
    }
    for (name, value) in entries {
        out.append_pair(name, value);
    }
    out.finish()
}

/// The body of a form sent with `POST`, and what its `Content-Type` says of it.
fn body(
    context: &mut Context,
    enctype: &str,
    encoding: &'static Encoding,
    entries: &[(JsValue, JsValue)],
) -> JsResult<FormBody> {
    match enctype {
        "multipart/form-data" => {
            let data = native::construct_global(context, "FormData", &[])?.into();
            for (name, value) in entries {
                call_method(&data, "append", &[name.clone(), value.clone()], context)?;
            }
            let (bytes, kind) = verve::xhr_body(&data, context)?;
            Ok(FormBody {
                content_type: kind.unwrap_or_default(),
                bytes,
            })
        }
        "text/plain" => {
            let mut text = String::new();
            for (name, value) in texts(context, entries)? {
                text.extend([name.as_str(), "=", &value, "\r\n"]);
            }
            Ok(FormBody {
                content_type: "text/plain".to_owned(),
                bytes: encoding.encode(&text).0.into_owned(),
            })
        }
        _ => Ok(FormBody {
            content_type: "application/x-www-form-urlencoded".to_owned(),
            bytes: urlencoded(&texts(context, entries)?, encoding).into_bytes(),
        }),
    }
}

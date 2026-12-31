//! `chrome.i18n` JS bindings (`getMessage`, `getUILanguage`, `getAcceptLanguages`,
//! `detectLanguage`).

use serde_json::Value;
use verve::boa_engine::{Context, JsObject, JsResult, JsValue};
use verve::native::{self, arg, js_text, text_of};

use crate::api::bridge::{current_ext, finish_call, json_to_js, take_callback};

/// Builds the `chrome.i18n` namespace object.
pub fn build(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[
            ("getMessage", 2, i18n_get_message),
            ("getUILanguage", 0, i18n_get_ui_language),
            ("getAcceptLanguages", 0, i18n_get_accept_languages),
            ("detectLanguage", 1, i18n_detect_language),
        ],
    )?;
    Ok(obj)
}

fn i18n_get_message(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let name = text_of(&arg(args, 0), context)?;
    let sub_arg = arg(args, 1);
    let mut subs = Vec::new();
    if !sub_arg.is_null_or_undefined() {
        if sub_arg.as_object().is_some_and(|o| o.is_array()) {
            for item in native::list_of(&sub_arg, context)? {
                subs.push(text_of(&item, context)?);
            }
        } else {
            subs.push(text_of(&sub_arg, context)?);
        }
    }
    Ok(js_text(&ext.i18n.message(&name, &subs)))
}

fn i18n_get_ui_language(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    Ok(js_text(ext.i18n.ui_language()))
}

fn i18n_get_accept_languages(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let langs: Vec<Value> = ext
        .host
        .accept_languages()
        .into_iter()
        .map(Value::String)
        .collect();
    let js = json_to_js(&Value::Array(langs), context)?;
    finish_call(context, cb, Ok(js))
}

fn i18n_detect_language(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (rest, cb) = take_callback(args);
    let text = text_of(&arg(rest, 0), context)?;
    let lang = heuristic_language(&text);
    let result = serde_json::json!({
        "isReliable": !text.trim().is_empty(),
        "languages": [{ "language": lang, "percentage": 100 }]
    });
    let js = json_to_js(&result, context)?;
    finish_call(context, cb, Ok(js))
}

fn heuristic_language(text: &str) -> &'static str {
    if text.chars().any(|c| ('\u{3040}'..='\u{30ff}').contains(&c)) {
        "ja"
    } else if text.chars().any(|c| ('\u{ac00}'..='\u{d7af}').contains(&c)) {
        "ko"
    } else if text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) {
        "zh"
    } else {
        "en"
    }
}

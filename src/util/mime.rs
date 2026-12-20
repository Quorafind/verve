//! `MIMEType` and `MIMEParams`: a type, its subtype, and its parameters.

use boa_engine::{
    Context, JsObject, JsResult, JsSymbol, JsValue, js_string, object::builtins::JsArray,
};

use crate::native::{arg_text, array, coded_error, get, invoke, js_text, type_error};

/// `MIMEType` and `MIMEParams`: a type, its subtype and its parameters, read from text and
/// written back.
pub(super) fn mime(context: &mut Context, util: &JsObject) -> JsResult<()> {
    let (params_class, _) = crate::native::class(
        context,
        crate::native::ClassSpec {
            name: "MIMEParams",
            init: |this, _, cx| {
                let pairs = JsArray::new(cx)?;
                crate::native::hidden(this, js_string!("__pairs"), pairs, cx)
            },
            methods: &[
                ("get", 1, |this, args, cx| {
                    let name = arg_text(args, 0, cx)?.to_ascii_lowercase();
                    for pair in mime_pairs(this, cx)? {
                        if pair.0 == name {
                            return Ok(js_text(&pair.1));
                        }
                    }
                    Ok(JsValue::null())
                }),
                ("has", 1, |this, args, cx| {
                    let name = arg_text(args, 0, cx)?.to_ascii_lowercase();
                    Ok(mime_pairs(this, cx)?.iter().any(|p| p.0 == name).into())
                }),
                ("set", 2, |this, args, cx| {
                    let name = arg_text(args, 0, cx)?.to_ascii_lowercase();
                    let value = arg_text(args, 1, cx)?;
                    let mut pairs = mime_pairs(this, cx)?;
                    match pairs.iter_mut().find(|p| p.0 == name) {
                        Some(pair) => pair.1 = value,
                        None => pairs.push((name, value)),
                    }
                    set_mime_pairs(this, pairs, cx)?;
                    Ok(JsValue::undefined())
                }),
                ("delete", 1, |this, args, cx| {
                    let name = arg_text(args, 0, cx)?.to_ascii_lowercase();
                    let pairs = mime_pairs(this, cx)?
                        .into_iter()
                        .filter(|p| p.0 != name)
                        .collect();
                    set_mime_pairs(this, pairs, cx)?;
                    Ok(JsValue::undefined())
                }),
                ("toString", 0, |this, _, cx| {
                    Ok(js_text(&mime_params_text(&mime_pairs(this, cx)?)))
                }),
                ("toJSON", 0, |this, _, cx| {
                    Ok(js_text(&mime_params_text(&mime_pairs(this, cx)?)))
                }),
                ("keys", 0, |this, _, cx| {
                    let keys: Vec<JsValue> = mime_pairs(this, cx)?
                        .iter()
                        .map(|p| js_text(&p.0))
                        .collect();
                    let list = array(cx, keys);
                    invoke(&list, "values", &[], cx)
                }),
                ("values", 0, |this, _, cx| {
                    let values: Vec<JsValue> = mime_pairs(this, cx)?
                        .iter()
                        .map(|p| js_text(&p.1))
                        .collect();
                    let list = array(cx, values);
                    invoke(&list, "values", &[], cx)
                }),
                ("entries", 0, |this, _, cx| {
                    let mut entries = Vec::new();
                    for (k, v) in mime_pairs(this, cx)? {
                        entries.push(array(cx, vec![js_text(&k), js_text(&v)]));
                    }
                    let list = array(cx, entries);
                    invoke(&list, "values", &[], cx)
                }),
            ],
            ..Default::default()
        },
    )?;
    let iterator_key = JsSymbol::iterator();
    let prototype = params_class.get(js_string!("prototype"), context)?;
    let entries = get(&prototype, "entries", context)?;
    if let Some(prototype) = prototype.as_object() {
        crate::native::hidden(&prototype, iterator_key, entries, context)?;
    }
    util.set(
        js_string!("MIMEParams"),
        params_class.clone(),
        false,
        context,
    )?;
    let (mime_class, _) = crate::native::class(
        context,
        crate::native::ClassSpec {
            name: "MIMEType",
            length: 1,
            init: |this, args, cx| {
                let text = arg_text(args, 0, cx)?;
                let (essence, rest) = text.split_once(';').unwrap_or((text.as_str(), ""));
                let Some((kind, subtype)) = essence.trim().split_once('/') else {
                    return Err(coded_error(
                        cx,
                        &format!("The MIME syntax for a type in \"{text}\" is invalid"),
                        "ERR_INVALID_MIME_SYNTAX",
                    ));
                };
                if kind.is_empty() || subtype.is_empty() {
                    return Err(coded_error(
                        cx,
                        &format!("The MIME syntax for a subtype in \"{text}\" is invalid"),
                        "ERR_INVALID_MIME_SYNTAX",
                    ));
                }
                crate::native::hidden(
                    this,
                    js_string!("__type"),
                    js_text(&kind.trim().to_ascii_lowercase()),
                    cx,
                )?;
                crate::native::hidden(
                    this,
                    js_string!("__subtype"),
                    js_text(&subtype.trim().to_ascii_lowercase()),
                    cx,
                )?;
                let util = crate::modules::node_module(cx, "util")?;
                let params_class = get(&util, "MIMEParams", cx)?;
                let params = params_class
                    .as_object()
                    .expect("a class")
                    .construct(&[], None, cx)?;
                let mut pairs = Vec::new();
                for part in rest.split(';') {
                    if let Some((k, v)) = part.split_once('=') {
                        let v = v.trim();
                        let v = v
                            .strip_prefix('"')
                            .and_then(|v| v.strip_suffix('"'))
                            .unwrap_or(v);
                        pairs.push((k.trim().to_ascii_lowercase(), v.to_owned()));
                    }
                }
                set_mime_pairs(&params.clone().into(), pairs, cx)?;
                crate::native::hidden(this, js_string!("params"), params, cx)?;
                Ok(())
            },
            accessors: &[
                (
                    "type",
                    |this, _, cx| get(this, "__type", cx),
                    Some(|this, args, cx| {
                        if let Some(o) = this.as_object() {
                            let v = arg_text(args, 0, cx)?.to_ascii_lowercase();
                            crate::native::hidden(&o, js_string!("__type"), js_text(&v), cx)?;
                        }
                        Ok(JsValue::undefined())
                    }),
                ),
                (
                    "subtype",
                    |this, _, cx| get(this, "__subtype", cx),
                    Some(|this, args, cx| {
                        if let Some(o) = this.as_object() {
                            let v = arg_text(args, 0, cx)?.to_ascii_lowercase();
                            crate::native::hidden(&o, js_string!("__subtype"), js_text(&v), cx)?;
                        }
                        Ok(JsValue::undefined())
                    }),
                ),
                (
                    "essence",
                    |this, _, cx| {
                        let kind = crate::print(&get(this, "__type", cx)?);
                        let subtype = crate::print(&get(this, "__subtype", cx)?);
                        Ok(js_text(&format!("{kind}/{subtype}")))
                    },
                    None,
                ),
            ],
            methods: &[("toString", 0, mime_text), ("toJSON", 0, mime_text)],
            ..Default::default()
        },
    )?;
    util.set(js_string!("MIMEType"), mime_class, false, context)?;
    Ok(())
}

fn mime_text(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let kind = crate::print(&get(this, "__type", context)?);
    let subtype = crate::print(&get(this, "__subtype", context)?);
    let params = get(this, "params", context)?;
    let pairs = match params.as_object() {
        Some(p) => mime_pairs(&p.into(), context)?,
        None => Vec::new(),
    };
    let rest = mime_params_text(&pairs);
    Ok(js_text(&if rest.is_empty() {
        format!("{kind}/{subtype}")
    } else {
        format!("{kind}/{subtype};{rest}")
    }))
}

fn mime_pairs(this: &JsValue, context: &mut Context) -> JsResult<Vec<(String, String)>> {
    let pairs = get(this, "__pairs", context)?;
    let mut out = Vec::new();
    for pair in crate::native::list_of(&pairs, context)? {
        let pair = crate::native::list_of(&pair, context)?;
        out.push((crate::print(&pair[0]), crate::print(&pair[1])));
    }
    Ok(out)
}

fn set_mime_pairs(
    this: &JsValue,
    pairs: Vec<(String, String)>,
    context: &mut Context,
) -> JsResult<()> {
    let Some(this) = this.as_object() else {
        return Err(type_error("not MIMEParams"));
    };
    let mut list = Vec::new();
    for (k, v) in pairs {
        list.push(array(context, vec![js_text(&k), js_text(&v)]));
    }
    let list = array(context, list);
    crate::native::hidden(&this, js_string!("__pairs"), list, context)
}

fn mime_params_text(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| {
            let plain = !v.is_empty()
                && v.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c));
            if plain {
                format!("{k}={v}")
            } else {
                format!("{k}=\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""))
            }
        })
        .collect::<Vec<_>>()
        .join(";")
}

//! Node's `util` (and `util/types`, and `sys`, its old name): `inspect` and `format` as Node
//! writes values, deep equality, `promisify` and `callbackify`, `inherits`, `deprecate`,
//! `debuglog`, and the type checks.
//!
//! `inspect` follows Node's own algorithm (`lib/internal/util/inspect.js`) closely, since what
//! it writes is read by people and, now and then, compared by code: strings in single quotes,
//! `{ a: 1 }`, `[ 1, 2, 3 ]`, `Map(1) { 'a' => 1 }`, `[Function: f]`, `<ref *1>` and
//! `[Circular *1]`, objects deeper than `depth` as `[Object]`, entries on one line while they fit
//! in `breakLength` and long arrays grouped in columns. A value's own
//! `[util.inspect.custom](depth, options, inspect)` is asked first, as Node asks it.
//!
//! The console formats what it is given the same way (`util.formatWithOptions`), so
//! `console.log('%s items', 3, { a: 1 })` reads as it does in Node and in Electron.

mod format_eq;
mod helpers;
mod inspect;
mod inspect_fmt;
mod mime;
mod types;

use boa_engine::{Context, JsResult, JsString, JsValue, js_string};

use crate::native::{array, exports, js_text, object};

#[cfg(feature = "node")]
pub(crate) use format_eq::deep_equal;
pub(crate) use format_eq::{console_text, format};
pub(crate) use inspect::{Compact, Options, default_options, inspect, quote, symbol_for};
#[cfg(feature = "node")]
pub(crate) use types::types_module;

/// `require('util')`.
pub(crate) fn util_module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let util = object(context);
    exports(context, &util, helpers::UTIL_FUNCTIONS)?;
    let types = types::make_types(context)?;
    util.set(js_string!("types"), types, false, context)?;
    for name in ["TextEncoder", "TextDecoder"] {
        let class = crate::native::global(context, name)?;
        util.set(JsString::from(name), class, false, context)?;
    }
    // `inspect.custom`, `inspect.defaultOptions`, `inspect.colors`, `inspect.styles`.
    let inspect_fn = util.get(js_string!("inspect"), context)?;
    let inspect_obj = inspect_fn.as_object().expect("a function");
    let custom = inspect::custom_symbol(context)?;
    inspect_obj.set(js_string!("custom"), custom, false, context)?;
    let defaults = object(context);
    let shown = Options::default().to_object(context)?;
    for key in [
        "showHidden",
        "depth",
        "colors",
        "customInspect",
        "showProxy",
        "maxArrayLength",
        "maxStringLength",
        "breakLength",
        "compact",
        "sorted",
        "getters",
        "numericSeparator",
    ] {
        let value = shown.get(JsString::from(key), context)?;
        defaults.set(JsString::from(key), value, false, context)?;
    }
    inspect_obj.set(js_string!("defaultOptions"), defaults, false, context)?;
    let colors = object(context);
    for (name, open, close) in helpers::ANSI {
        let pair = array(context, vec![(*open).into(), (*close).into()]);
        colors.set(JsString::from(*name), pair, false, context)?;
    }
    inspect_obj.set(js_string!("colors"), colors, false, context)?;
    let styles = object(context);
    for (style, colour) in [
        ("special", "cyan"),
        ("number", "yellow"),
        ("bigint", "yellow"),
        ("boolean", "yellow"),
        ("undefined", "grey"),
        ("null", "bold"),
        ("string", "green"),
        ("symbol", "green"),
        ("date", "magenta"),
        ("regexp", "red"),
        ("module", "underline"),
    ] {
        styles.set(JsString::from(style), js_text(colour), false, context)?;
    }
    inspect_obj.set(js_string!("styles"), styles, false, context)?;
    // `promisify.custom`.
    let promisify_fn = util.get(js_string!("promisify"), context)?;
    let promisify_custom = symbol_for(context, "nodejs.util.promisify.custom")?;
    promisify_fn.as_object().expect("a function").set(
        js_string!("custom"),
        promisify_custom,
        false,
        context,
    )?;
    // `debug` is `debuglog`'s other name.
    let debuglog_fn = util.get(js_string!("debuglog"), context)?;
    util.set(js_string!("debug"), debuglog_fn, false, context)?;
    mime::mime(context, &util)?;
    Ok(util.into())
}

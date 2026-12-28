//! Core `util.inspect`: options, ANSI styling, primitives, cycle tracking, and value dispatch.

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsSymbol, JsValue, js_string,
    native_function::NativeFunctionPointer,
    object::builtins::{
        JsArrayBuffer, JsDataView, JsDate, JsMap, JsMapIterator, JsPromise, JsProxy, JsRegExp,
        JsSet, JsSetIterator, JsSharedArrayBuffer, JsTypedArray, JsWeakMap, JsWeakSet,
    },
    property::PropertyKey,
};

use crate::native::{arg, arg_text, function, get, js_text, object, text_of};

use super::inspect_fmt::{format_entries, format_error, format_property, function_base, reduce};
use super::types::{boxed, constructor_name, descriptor, is_error, is_index, own_keys};

/// How `compact` was given: `true`, or a number (`false` is 0).
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Compact {
    True,
    Level(u32),
}

/// `inspect`'s options, as Node names them.
#[derive(Clone)]
pub(crate) struct Options {
    pub show_hidden: bool,
    /// How deep to go; infinite for `depth: null` or `Infinity`.
    pub depth: f64,
    pub colors: bool,
    pub custom_inspect: bool,
    pub max_array_length: f64,
    pub max_string_length: f64,
    pub break_length: f64,
    pub compact: Compact,
    pub sorted: bool,
    pub getters: bool,
    pub numeric_separator: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            show_hidden: false,
            depth: 2.,
            colors: false,
            custom_inspect: true,
            max_array_length: 100.,
            max_string_length: 10000.,
            break_length: 128.,
            compact: Compact::Level(3),
            sorted: false,
            getters: false,
            numeric_separator: false,
        }
    }
}

impl Options {
    /// The options `given` sets, over these.
    pub(crate) fn with(mut self, given: &JsValue, context: &mut Context) -> JsResult<Self> {
        let Some(given) = given.as_object() else {
            return Ok(self);
        };
        let read = |name: &str, context: &mut Context| -> JsResult<Option<JsValue>> {
            let value = given.get(JsString::from(name), context)?;
            Ok((!value.is_undefined()).then_some(value))
        };
        let length = |value: JsValue, context: &mut Context| -> JsResult<f64> {
            Ok(if value.is_null() {
                f64::INFINITY
            } else {
                value.to_number(context)?.max(0.)
            })
        };
        if let Some(v) = read("showHidden", context)? {
            self.show_hidden = v.to_boolean();
        }
        if let Some(v) = read("depth", context)? {
            self.depth = length(v, context)?;
        }
        if let Some(v) = read("colors", context)? {
            self.colors = v.to_boolean();
        }
        if let Some(v) = read("customInspect", context)? {
            self.custom_inspect = v.to_boolean();
        }
        if let Some(v) = read("maxArrayLength", context)? {
            self.max_array_length = length(v, context)?;
        }
        if let Some(v) = read("maxStringLength", context)? {
            self.max_string_length = length(v, context)?;
        }
        if let Some(v) = read("breakLength", context)? {
            self.break_length = v.to_number(context)?;
        }
        if let Some(v) = read("compact", context)? {
            self.compact = match v.as_boolean() {
                Some(true) => Compact::True,
                Some(false) => Compact::Level(0),
                None => Compact::Level(v.to_number(context)?.max(0.) as u32),
            };
        }
        if let Some(v) = read("sorted", context)? {
            self.sorted = v.to_boolean();
        }
        if let Some(v) = read("getters", context)? {
            self.getters = v.to_boolean();
        }
        if let Some(v) = read("numericSeparator", context)? {
            self.numeric_separator = v.to_boolean();
        }
        Ok(self)
    }

    /// These options as an object, as a custom inspect function is handed them.
    pub(super) fn to_object(&self, context: &mut Context) -> JsResult<JsObject> {
        let out = object(context);
        let depth = if self.depth.is_infinite() {
            JsValue::null()
        } else {
            self.depth.into()
        };
        let compact = match self.compact {
            Compact::True => JsValue::from(true),
            Compact::Level(0) => false.into(),
            Compact::Level(n) => n.into(),
        };
        let infinite = |n: f64| {
            if n.is_infinite() {
                JsValue::from(f64::INFINITY)
            } else {
                n.into()
            }
        };
        let fields: [(&str, JsValue); 11] = [
            ("showHidden", self.show_hidden.into()),
            ("depth", depth),
            ("colors", self.colors.into()),
            ("customInspect", self.custom_inspect.into()),
            ("showProxy", false.into()),
            ("maxArrayLength", infinite(self.max_array_length)),
            ("maxStringLength", infinite(self.max_string_length)),
            ("breakLength", self.break_length.into()),
            ("compact", compact),
            ("sorted", self.sorted.into()),
            ("getters", self.getters.into()),
        ];
        for (key, value) in fields {
            out.set(JsString::from(key), value, false, context)?;
        }
        out.set(
            js_string!("numericSeparator"),
            self.numeric_separator,
            false,
            context,
        )?;
        let stylize: NativeFunctionPointer = if self.colors {
            |_, args, cx| {
                let text = arg_text(args, 0, cx)?;
                let style = arg_text(args, 1, cx)?;
                Ok(js_text(&paint(&text, &style)))
            }
        } else {
            |_, args, cx| Ok(js_text(&arg_text(args, 0, cx)?))
        };
        let stylize = function(context, "stylize", 2, stylize);
        out.set(js_string!("stylize"), stylize, false, context)?;
        Ok(out)
    }
}

/// The options `util.inspect.defaultOptions` holds now, when `util` has been made; Node's own
/// defaults otherwise.
pub(crate) fn default_options(context: &mut Context) -> JsResult<Options> {
    let made = crate::shared(context)
        .builtins
        .borrow()
        .get("util")
        .cloned();
    let Some(util) = made else {
        return Ok(Options::default());
    };
    let inspect_fn = get(&util, "inspect", context)?;
    let defaults = get(&inspect_fn, "defaultOptions", context)?;
    Options::default().with(&defaults, context)
}

/// The `util.inspect` function of this realm.
fn util_inspect_function(context: &mut Context) -> JsResult<JsValue> {
    let util = crate::modules::node_module(context, "util")?;
    get(&util, "inspect", context)
}

/// `inspect(value, options)`, or the old `inspect(value, showHidden, depth, colors)`.
pub(super) fn inspect_native(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let mut options = default_options(context)?;
    let second = arg(args, 1);
    if second.is_object() {
        options = options.with(&second, context)?;
    } else if args.len() > 1 {
        if !second.is_undefined() {
            options.show_hidden = second.to_boolean();
        }
        let depth = arg(args, 2);
        if args.len() > 2 && !depth.is_undefined() {
            options.depth = if depth.is_null() {
                f64::INFINITY
            } else {
                depth.to_number(context)?
            };
        }
        let colors = arg(args, 3);
        if !colors.is_undefined() {
            options.colors = colors.to_boolean();
        }
    }
    Ok(js_text(&inspect(&arg(args, 0), &options, context)?))
}

/// The ANSI colours Node gives each kind of value when `colors` is on.
fn style_colour(style: &str) -> Option<(u8, u8)> {
    Some(match style {
        "special" => (36, 39),
        "number" | "bigint" | "boolean" => (33, 39),
        "undefined" => (90, 39),
        "null" => (1, 22),
        "string" | "symbol" => (32, 39),
        "date" => (35, 39),
        "regexp" => (31, 39),
        "module" => (4, 24),
        _ => return None,
    })
}

fn paint(text: &str, style: &str) -> String {
    match style_colour(style) {
        Some((open, close)) => format!("\u{1b}[{open}m{text}\u{1b}[{close}m"),
        None => text.to_owned(),
    }
}

/// How long `text` is as JavaScript counts it, colours left out.
pub(super) fn width(text: &str) -> usize {
    let mut length = 0;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            for d in chars.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        length += c.len_utf16();
    }
    length
}

/// What `inspect` keeps while it walks a value.
pub(super) struct Walk {
    pub(super) options: Options,
    pub(super) indentation: usize,
    pub(super) current_depth: usize,
    seen: Vec<JsObject>,
    circular: Vec<JsObject>,
}

impl Walk {
    pub(super) fn stylize(&self, text: &str, style: &str) -> String {
        if self.options.colors {
            paint(text, style)
        } else {
            text.to_owned()
        }
    }

    /// A walk with no colours, for a boxed primitive's value.
    fn clone_plain(&self) -> Walk {
        let mut options = self.options.clone();
        options.colors = false;
        Walk {
            options,
            indentation: self.indentation,
            current_depth: self.current_depth,
            seen: Vec::new(),
            circular: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Extras {
    Object,
    Array,
}

/// `value` as `util.inspect` writes it with `options`.
pub(crate) fn inspect(
    value: &JsValue,
    options: &Options,
    context: &mut Context,
) -> JsResult<String> {
    let mut walk = Walk {
        options: options.clone(),
        indentation: 0,
        current_depth: 0,
        seen: Vec::new(),
        circular: Vec::new(),
    };
    format_value(&mut walk, value, 0, context)
}

/// A string in quotes, as Node quotes it: single quotes, unless the string has one and no
/// double quote (then double), or has both and no backtick (then backticks); control
/// characters escaped.
pub(crate) fn quote(text: &str) -> String {
    let quote = if !text.contains('\'') {
        '\''
    } else if !text.contains('"') {
        '"'
    } else if !text.contains('`') && !text.contains("${") {
        '`'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        match c {
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (0x7f..=0x9f).contains(&(c as u32)) => {
                out.push_str(&format!("\\x{:02X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// A number as Node writes it: `-0` kept, and with `numericSeparator` `1_000_000`.
pub(super) fn number_text(n: f64, separator: bool) -> String {
    if n == 0. && n.is_sign_negative() {
        return "-0".into();
    }
    let text = crate::print(&JsValue::from(n));
    if !separator || !n.is_finite() || text.contains('e') {
        return text;
    }
    let (int, frac) = match text.split_once('.') {
        Some((i, f)) => (i.to_owned(), Some(f.to_owned())),
        None => (text.clone(), None),
    };
    let (sign, digits) = int
        .strip_prefix('-')
        .map_or(("", int.as_str()), |d| ("-", d));
    let mut grouped = String::new();
    for (at, c) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at) % 3 == 0 {
            grouped.push('_');
        }
        grouped.push(c);
    }
    match frac {
        Some(frac) => {
            let mut f = String::new();
            for (at, c) in frac.chars().enumerate() {
                if at > 0 && at % 3 == 0 {
                    f.push('_');
                }
                f.push(c);
            }
            format!("{sign}{grouped}.{f}")
        }
        None => format!("{sign}{grouped}"),
    }
}

pub(super) fn format_primitive(
    walk: &Walk,
    value: &JsValue,
    context: &mut Context,
) -> JsResult<String> {
    if let Some(text) = value.as_string() {
        let mut text = text.to_std_string_escaped();
        let mut trailer = String::new();
        let units = text.encode_utf16().count();
        if (units as f64) > walk.options.max_string_length {
            let keep = walk.options.max_string_length as usize;
            let remaining = units - keep;
            let kept: Vec<u16> = text.encode_utf16().take(keep).collect();
            text = String::from_utf16_lossy(&kept);
            trailer = format!(
                "... {remaining} more character{}",
                if remaining > 1 { "s" } else { "" }
            );
        }
        let units = text.encode_utf16().count() as f64;
        if walk.options.compact != Compact::True
            && units > 16.
            && units > walk.options.break_length - walk.indentation as f64 - 4.
        {
            // Long text, a line at a time, joined with `+`.
            let mut lines = Vec::new();
            let mut start = 0;
            for (at, c) in text.char_indices() {
                if c == '\n' {
                    lines.push(&text[start..=at]);
                    start = at + 1;
                }
            }
            if start < text.len() {
                lines.push(&text[start..]);
            }
            let joiner = format!(" +\n{}", " ".repeat(walk.indentation + 2));
            let parts: Vec<String> = lines
                .iter()
                .map(|l| walk.stylize(&quote(l), "string"))
                .collect();
            return Ok(parts.join(&joiner) + &trailer);
        }
        return Ok(walk.stylize(&quote(&text), "string") + &trailer);
    }
    if let Some(n) = value.as_number() {
        return Ok(walk.stylize(&number_text(n, walk.options.numeric_separator), "number"));
    }
    if let Some(n) = value.as_bigint() {
        return Ok(walk.stylize(&format!("{}n", n.to_string_radix(10)), "bigint"));
    }
    if let Some(b) = value.as_boolean() {
        return Ok(walk.stylize(if b { "true" } else { "false" }, "boolean"));
    }
    if value.is_undefined() {
        return Ok(walk.stylize("undefined", "undefined"));
    }
    if value.is_null() {
        return Ok(walk.stylize("null", "null"));
    }
    if let Some(symbol) = value.as_symbol() {
        return Ok(walk.stylize(
            &symbol.descriptive_string().to_std_string_escaped(),
            "symbol",
        ));
    }
    text_of(value, context)
}

/// The symbol a value's own inspect function is kept under: `util.inspect.custom`.
pub(super) fn custom_symbol(context: &mut Context) -> JsResult<JsValue> {
    static CUSTOM: std::sync::OnceLock<JsSymbol> = std::sync::OnceLock::new();
    if let Some(symbol) = CUSTOM.get() {
        return Ok(symbol.clone().into());
    }
    let symbol = symbol_for(context, "nodejs.util.inspect.custom")?;
    if let Some(found) = symbol.as_symbol() {
        let _ = CUSTOM.set(found);
    }
    Ok(symbol)
}

/// `Symbol.for(key)`: the one symbol every realm, on any thread, gets for `key`.
pub(crate) fn symbol_for(context: &mut Context, key: &str) -> JsResult<JsValue> {
    let symbol = context.intrinsics().constructors().symbol().constructor();
    let for_fn = symbol.get(js_string!("for"), context)?;
    crate::call(context, &for_fn, &JsValue::undefined(), &[js_text(key)])
}

pub(super) fn format_value(
    walk: &mut Walk,
    value: &JsValue,
    recurse: usize,
    context: &mut Context,
) -> JsResult<String> {
    let Some(target) = value.as_object() else {
        return format_primitive(walk, value, context);
    };
    // Node writes a Proxy as its target, without running its traps; Boa does not hand the
    // target out. A callable proxy (for example, a library's stand-in for anything) is written
    // as the function it is, its keys not walked: a trap may make a fresh value for every name
    // asked, and walking those never ends.
    if target.is_callable() && JsProxy::from_object(target.clone()).is_ok() {
        let base = function_base(&target, &Some("Function".to_owned()), "", context)?;
        return Ok(walk.stylize(&base, "special"));
    }
    if walk.options.custom_inspect {
        let symbol = custom_symbol(context)?;
        let custom = target.get(symbol.to_property_key(context)?, context)?;
        let inspect_fn = util_inspect_function(context)?;
        if custom.is_callable() && custom != inspect_fn && !is_own_prototype(&target, context)? {
            let depth = walk.options.depth - recurse as f64;
            let options = walk.options.to_object(context)?;
            options.set(
                js_string!("depth"),
                if depth.is_infinite() {
                    JsValue::null()
                } else {
                    depth.into()
                },
                false,
                context,
            )?;
            let returned = crate::call(
                context,
                &custom,
                value,
                &[depth.into(), options.into(), inspect_fn],
            )?;
            if returned != *value {
                if !returned.is_string() {
                    return format_value(walk, &returned, recurse, context);
                }
                let text = crate::print(&returned);
                return Ok(text.replace('\n', &format!("\n{}", " ".repeat(walk.indentation))));
            }
        }
    }
    if walk.seen.iter().any(|seen| JsObject::equals(seen, &target)) {
        let index = match walk
            .circular
            .iter()
            .position(|c| JsObject::equals(c, &target))
        {
            Some(at) => at + 1,
            None => {
                walk.circular.push(target.clone());
                walk.circular.len()
            }
        };
        return Ok(walk.stylize(&format!("[Circular *{index}]"), "special"));
    }
    format_raw(walk, &target, recurse, context)
}

/// Whether `target` is its own constructor's `prototype` — `Foo.prototype` itself, whose
/// inspect function is not asked about itself.
fn is_own_prototype(target: &JsObject, context: &mut Context) -> JsResult<bool> {
    let constructor = target.get(js_string!("constructor"), context)?;
    let Some(constructor) = constructor.as_object() else {
        return Ok(false);
    };
    let prototype = constructor.get(js_string!("prototype"), context)?;
    Ok(prototype
        .as_object()
        .is_some_and(|p| JsObject::equals(&p, target)))
}

fn prefix(constructor: &Option<String>, tag: &str, fallback: &str, size: &str) -> String {
    match constructor {
        None if !tag.is_empty() && fallback != tag => {
            format!("[{fallback}{size}: null prototype] [{tag}] ")
        }
        None => format!("[{fallback}{size}: null prototype] "),
        Some(name) if !tag.is_empty() && name != tag => format!("{name}{size} [{tag}] "),
        Some(name) => format!("{name}{size} "),
    }
}

/// What makes the entries of a value: its items before its keys.
pub(super) enum Entries {
    None,
    Array(JsObject),
    TypedArray(JsObject),
    Set,
    Map,
    ArrayBuffer(Vec<u8>),
    Promise(JsPromise),
    Weak,
}

fn format_raw(
    walk: &mut Walk,
    target: &JsObject,
    recurse: usize,
    context: &mut Context,
) -> JsResult<String> {
    let value: JsValue = target.clone().into();
    let constructor = constructor_name(target, context)?;
    let mut tag = match target.get(JsSymbol::to_string_tag(), context)? {
        t if t.is_string() => crate::print(&t),
        _ => String::new(),
    };
    if !tag.is_empty() {
        let key: PropertyKey = JsSymbol::to_string_tag().into();
        let listed = match descriptor(target, &key, context)? {
            Some(d) => walk.options.show_hidden || d.enumerable,
            None => false,
        };
        if listed {
            tag.clear();
        }
    }
    let hidden = walk.options.show_hidden;
    let mut keys: Vec<PropertyKey>;
    let mut base = String::new();
    let mut braces = (String::from("{"), String::from("}"));
    let mut extras = Extras::Object;
    let mut entries = Entries::None;

    if target.is_array() {
        let length = target
            .get(js_string!("length"), context)?
            .to_length(context)?;
        let shown_prefix = if constructor.as_deref() != Some("Array") || !tag.is_empty() {
            prefix(&constructor, &tag, "Array", &format!("({length})"))
        } else {
            String::new()
        };
        keys = own_keys(target, hidden, context)?
            .into_iter()
            .filter(|k| !is_index(k))
            .collect();
        braces = (format!("{shown_prefix}["), "]".into());
        if length == 0 && keys.is_empty() {
            return Ok(format!("{}]", braces.0));
        }
        extras = Extras::Array;
        entries = Entries::Array(target.clone());
    } else if let Ok(set) = JsSet::from_object(target.clone()) {
        let size = set.size();
        let shown_prefix = prefix(&constructor, &tag, "Set", &format!("({size})"));
        keys = own_keys(target, hidden, context)?;
        if size == 0 && keys.is_empty() {
            return Ok(format!("{shown_prefix}{{}}"));
        }
        braces = (format!("{shown_prefix}{{"), "}".into());
        entries = Entries::Set;
    } else if let Ok(map) = JsMap::from_object(target.clone()) {
        let size = map.get_size(context)?.to_length(context)?;
        let shown_prefix = prefix(&constructor, &tag, "Map", &format!("({size})"));
        keys = own_keys(target, hidden, context)?;
        if size == 0 && keys.is_empty() {
            return Ok(format!("{shown_prefix}{{}}"));
        }
        braces = (format!("{shown_prefix}{{"), "}".into());
        entries = Entries::Map;
    } else if let Ok(typed) = JsTypedArray::from_object(target.clone()) {
        keys = own_keys(target, hidden, context)?
            .into_iter()
            .filter(|k| !is_index(k))
            .collect();
        let size = typed.length(context)?;
        let fallback = match constructor {
            None => typed
                .kind()
                .map(|k| format!("{k:?}Array"))
                .unwrap_or_default(),
            Some(_) => String::new(),
        };
        let shown_prefix = prefix(&constructor, &tag, &fallback, &format!("({size})"));
        braces = (format!("{shown_prefix}["), "]".into());
        if size == 0 && keys.is_empty() && !hidden {
            return Ok(format!("{}]", braces.0));
        }
        extras = Extras::Array;
        entries = Entries::TypedArray(target.clone());
    } else if JsMapIterator::from_object(target.clone()).is_ok()
        || JsSetIterator::from_object(target.clone()).is_ok()
    {
        // Its items cannot be read without taking them from whoever iterates it.
        keys = own_keys(target, hidden, context)?;
        braces = (
            format!("{}{{", prefix(&constructor, &tag, "Object", "")),
            "}".into(),
        );
        if keys.is_empty() {
            return Ok(format!("{}}}", braces.0));
        }
    } else {
        keys = own_keys(target, hidden, context)?;
        if target.is_callable() {
            base = function_base(target, &constructor, &tag, context)?;
            if keys.is_empty() {
                return Ok(walk.stylize(&base, "special"));
            }
        } else if constructor.as_deref() == Some("Object")
            && boxed(target).is_none()
            && !is_error(target, context)
            && JsPromise::from_object(target.clone()).is_err()
            && JsArrayBuffer::from_object(target.clone()).is_err()
        {
            if !tag.is_empty() {
                braces.0 = format!("{}{{", prefix(&constructor, &tag, "Object", ""));
            }
            if keys.is_empty() {
                return Ok(format!("{}}}", braces.0));
            }
        } else if let Ok(regexp) = JsRegExp::from_object(target.clone()) {
            base = regexp.to_string(context)?;
            let shown_prefix = prefix(&constructor, &tag, "RegExp", "");
            if shown_prefix != "RegExp " {
                base = format!("{shown_prefix}{base}");
            }
            if keys.is_empty() || walk.options.depth < recurse as f64 {
                return Ok(walk.stylize(&base, "regexp"));
            }
        } else if let Ok(date) = JsDate::from_object(target.clone()) {
            let time = date.get_time(context)?.to_number(context)?;
            base = if time.is_nan() {
                "Invalid Date".into()
            } else {
                crate::print(&date.to_iso_string(context)?)
            };
            let shown_prefix = prefix(&constructor, &tag, "Date", "");
            if shown_prefix != "Date " {
                base = format!("{shown_prefix}{base}");
            }
            if keys.is_empty() {
                return Ok(walk.stylize(&base, "date"));
            }
        } else if is_error(target, context) {
            base = format_error(walk, target, &mut keys, context)?;
            if keys.is_empty() {
                return Ok(base);
            }
        } else if let Ok(buffer) = JsArrayBuffer::from_object(target.clone()) {
            let shown_prefix = prefix(&constructor, &tag, "ArrayBuffer", "");
            braces.0 = format!("{shown_prefix}{{");
            keys.insert(0, js_string!("byteLength").into());
            entries = Entries::ArrayBuffer(buffer.to_vec().unwrap_or_default());
        } else if JsSharedArrayBuffer::from_object(target.clone()).is_ok() {
            let shown_prefix = prefix(&constructor, &tag, "SharedArrayBuffer", "");
            braces.0 = format!("{shown_prefix}{{");
            keys.insert(0, js_string!("byteLength").into());
        } else if JsDataView::from_object(target.clone()).is_ok() {
            braces.0 = format!("{}{{", prefix(&constructor, &tag, "DataView", ""));
            for (at, key) in ["byteLength", "byteOffset", "buffer"]
                .into_iter()
                .enumerate()
            {
                keys.insert(at, JsString::from(key).into());
            }
        } else if let Ok(promise) = JsPromise::from_object(target.clone()) {
            braces.0 = format!("{}{{", prefix(&constructor, &tag, "Promise", ""));
            entries = Entries::Promise(promise);
        } else if JsWeakSet::from_object(target.clone()).is_ok() {
            braces.0 = format!("{}{{", prefix(&constructor, &tag, "WeakSet", ""));
            entries = Entries::Weak;
        } else if JsWeakMap::from_object(target.clone()).is_ok() {
            braces.0 = format!("{}{{", prefix(&constructor, &tag, "WeakMap", ""));
            entries = Entries::Weak;
        } else if let Some((kind, primitive)) = boxed(target) {
            if kind == "String" {
                keys.retain(|k| !is_index(k));
            }
            let plain = walk.clone_plain();
            let shown = format_primitive(&plain, &primitive, context)?;
            let mut text = format!("[{kind}");
            if constructor.as_deref() != Some(kind) {
                match &constructor {
                    None => text.push_str(" (null prototype)"),
                    Some(name) => text.push_str(&format!(" ({name})")),
                }
            }
            text.push_str(&format!(": {shown}]"));
            if !tag.is_empty() && constructor.as_deref() != Some(tag.as_str()) {
                text.push_str(&format!(" [{tag}]"));
            }
            base = walk.stylize(
                &text,
                if kind == "Symbol" {
                    "symbol"
                } else {
                    "special"
                },
            );
            if keys.is_empty() {
                return Ok(base);
            }
        } else {
            let shown_prefix = prefix(&constructor, &tag, "Object", "");
            if keys.is_empty() {
                return Ok(format!("{shown_prefix}{{}}"));
            }
            braces.0 = format!("{shown_prefix}{{");
        }
    }

    if walk.options.depth < recurse as f64 {
        let fallback = if target.is_array() { "Array" } else { "Object" };
        let name = prefix(&constructor, &tag, fallback, "");
        let name = name.trim_end();
        let shown = if constructor.is_some() {
            format!("[{name}]")
        } else {
            name.to_owned()
        };
        return Ok(walk.stylize(&shown, "special"));
    }

    let recurse = recurse + 1;
    walk.seen.push(target.clone());
    walk.current_depth = recurse;
    let mut output = format_entries(walk, &value, &entries, recurse, context)?;
    for key in &keys {
        output.push(format_property(
            walk, target, key, recurse, extras, context,
        )?);
    }
    walk.seen.pop();

    if let Some(index) = walk
        .circular
        .iter()
        .position(|c| JsObject::equals(c, target))
    {
        let reference = walk.stylize(&format!("<ref *{}>", index + 1), "special");
        if walk.options.compact != Compact::True {
            base = if base.is_empty() {
                reference
            } else {
                format!("{reference} {base}")
            };
        } else {
            braces.0 = format!("{reference} {}", braces.0);
        }
    }

    if walk.options.sorted {
        if extras == Extras::Object {
            output.sort();
        } else if keys.len() > 1 {
            let from = output.len() - keys.len();
            output[from..].sort();
        }
    }
    Ok(reduce(
        walk,
        output,
        &base,
        &braces,
        extras,
        recurse,
        Some(&value),
        context,
    ))
}

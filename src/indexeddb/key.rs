//! IndexedDB keys, key paths, and `IDBKeyRange`.

use std::cmp::Ordering;

use boa_engine::{
    Context, JsResult, JsValue, js_string,
    native_function::NativeFunctionPointer,
    object::builtins::{JsArray, JsDate, JsUint8Array},
};
use serde::{Deserialize, Serialize};

use super::storage::Stored;
use super::{data_error, with_proto};
use crate::native::{arg, hidden, js_text, list_from, text_of};

/// A key, ordered as IndexedDB orders them: numbers, then dates, strings, binary, arrays.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Key {
    Number(f64),
    Date(f64),
    String(String),
    Binary(Vec<u8>),
    Array(Vec<Key>),
}

impl Key {
    fn rank(&self) -> u8 {
        match self {
            Key::Number(_) => 0,
            Key::Date(_) => 1,
            Key::String(_) => 2,
            Key::Binary(_) => 3,
            Key::Array(_) => 4,
        }
    }
}

impl Eq for Key {}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Key::Number(a), Key::Number(b)) | (Key::Date(a), Key::Date(b)) => a.total_cmp(b),
            // Strings compare by their UTF-16 code units, as JavaScript's do.
            (Key::String(a), Key::String(b)) => a.encode_utf16().cmp(b.encode_utf16()),
            (Key::Binary(a), Key::Binary(b)) => a.cmp(b),
            (Key::Array(a), Key::Array(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

/// A value as a key, or `None` when it is not a valid one.
pub(super) fn key_of(value: &JsValue, context: &mut Context) -> JsResult<Option<Key>> {
    if let Some(n) = value.as_number() {
        return Ok((!n.is_nan()).then_some(Key::Number(n)));
    }
    if let Some(s) = value.as_string() {
        return Ok(Some(Key::String(s.to_std_string_escaped())));
    }
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    if let Ok(date) = JsDate::from_object(object.clone()) {
        let time = date.get_time(context)?.to_number(context)?;
        return Ok((!time.is_nan()).then_some(Key::Date(time)));
    }
    if object.is_array() {
        let mut keys = Vec::new();
        for item in list_from(value, context)? {
            match key_of(&item, context)? {
                Some(key) => keys.push(key),
                None => return Ok(None),
            }
        }
        return Ok(Some(Key::Array(keys)));
    }
    if let Some(bytes) = crate::encoding::bytes_of(value, context)? {
        return Ok(Some(Key::Binary(bytes)));
    }
    Ok(None)
}

pub(super) fn require_key(value: &JsValue, context: &mut Context) -> JsResult<Key> {
    key_of(value, context)?.ok_or_else(|| data_error("The parameter is not a valid key."))
}

pub(super) fn key_value(key: &Key, context: &mut Context) -> JsResult<JsValue> {
    Ok(match key {
        Key::Number(n) => (*n).into(),
        Key::String(s) => js_text(s),
        Key::Date(t) => {
            let date = JsDate::new(context);
            date.set_time(*t, context)?;
            date.into()
        }
        Key::Binary(bytes) => JsUint8Array::from_iter(bytes.clone(), context)?.buffer(context)?,
        Key::Array(keys) => {
            let mut items = Vec::new();
            for key in keys {
                items.push(key_value(key, context)?);
            }
            JsArray::from_iter(items, context).into()
        }
    })
}

// ─── Key paths ──────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum KeyPath {
    One(String),
    Many(Vec<String>),
}

pub(super) fn key_path_of(value: &JsValue, context: &mut Context) -> JsResult<Option<KeyPath>> {
    if value.is_null_or_undefined() {
        return Ok(None);
    }
    if value.as_object().is_some_and(|o| o.is_array()) {
        let mut paths = Vec::new();
        for item in list_from(value, context)? {
            paths.push(text_of(&item, context)?);
        }
        return Ok(Some(KeyPath::Many(paths)));
    }
    Ok(Some(KeyPath::One(text_of(value, context)?)))
}

pub(super) fn key_path_value(path: &Option<KeyPath>, context: &mut Context) -> JsResult<JsValue> {
    Ok(match path {
        None => JsValue::null(),
        Some(KeyPath::One(p)) => js_text(p),
        Some(KeyPath::Many(ps)) => {
            let items: Vec<JsValue> = ps.iter().map(|p| js_text(p)).collect();
            JsArray::from_iter(items, context).into()
        }
    })
}

/// What `path` reads in a kept value: `a.b` field by field; `""` the value itself.
fn stored_at<'a>(value: &'a Stored, path: &str) -> Option<&'a Stored> {
    if path.is_empty() {
        return Some(value);
    }
    let mut at = value;
    for part in path.split('.') {
        at = match at {
            Stored::Object(fields) => &fields.iter().find(|(n, _)| n == part)?.1,
            Stored::Array(_) if part == "length" => return None,
            _ => return None,
        };
    }
    Some(at)
}

fn stored_key(value: &Stored) -> Option<Key> {
    Some(match value {
        Stored::Number(n) if !n.is_nan() => Key::Number(*n),
        Stored::String(s) => Key::String(s.clone()),
        Stored::Date(t) if !t.is_nan() => Key::Date(*t),
        Stored::Bytes(bytes, _) => Key::Binary(bytes.clone()),
        Stored::Array(items) => {
            Key::Array(items.iter().map(stored_key).collect::<Option<Vec<_>>>()?)
        }
        _ => return None,
    })
}

pub(super) fn extract_key(value: &Stored, path: &KeyPath) -> Option<Key> {
    match path {
        KeyPath::One(p) => stored_key(stored_at(value, p)?),
        KeyPath::Many(ps) => Some(Key::Array(
            ps.iter()
                .map(|p| stored_at(value, p).and_then(stored_key))
                .collect::<Option<Vec<_>>>()?,
        )),
    }
}

/// Writes `key` into the value at `path`, for a store that makes its own keys.
pub(super) fn inject_key(value: &mut Stored, path: &str, key: &Key) {
    let parts: Vec<&str> = path.split('.').collect();
    let mut at = value;
    for (i, part) in parts.iter().enumerate() {
        let Stored::Object(fields) = at else { return };
        if i + 1 == parts.len() {
            let stored = match key {
                Key::Number(n) => Stored::Number(*n),
                Key::String(s) => Stored::String(s.clone()),
                _ => return,
            };
            fields.retain(|(n, _)| n != part);
            fields.push((part.to_string(), stored));
            return;
        }
        if !fields.iter().any(|(n, _)| n == part) {
            fields.push((part.to_string(), Stored::Object(Vec::new())));
        }
        at = &mut fields
            .iter_mut()
            .find(|(n, _)| n == part)
            .expect("just made")
            .1;
    }
}

// ─── IDBKeyRange ────────────────────────────────────────────────────────────────────────────

/// A key range: `lower`/`upper`, each open or not.
#[derive(Clone, Debug, PartialEq)]
pub struct Range {
    lower: Option<Key>,
    upper: Option<Key>,
    lower_open: bool,
    upper_open: bool,
}

impl Range {
    fn all() -> Self {
        Range {
            lower: None,
            upper: None,
            lower_open: false,
            upper_open: false,
        }
    }

    fn only(key: Key) -> Self {
        Range {
            lower: Some(key.clone()),
            upper: Some(key),
            lower_open: false,
            upper_open: false,
        }
    }

    pub(super) fn contains(&self, key: &Key) -> bool {
        let above = match &self.lower {
            None => true,
            Some(l) => {
                if self.lower_open {
                    key > l
                } else {
                    key >= l
                }
            }
        };
        let below = match &self.upper {
            None => true,
            Some(u) => {
                if self.upper_open {
                    key < u
                } else {
                    key <= u
                }
            }
        };
        above && below
    }
}

/// What a request was asked with: a key range, a key, or nothing.
pub(super) fn range_of(value: &JsValue, context: &mut Context) -> JsResult<Range> {
    if value.is_null_or_undefined() {
        return Ok(Range::all());
    }
    if let Some(object) = value.as_object()
        && object.has_own_property(js_string!("__range"), context)?
    {
        let lower = object.get(js_string!("lower"), context)?;
        let upper = object.get(js_string!("upper"), context)?;
        return Ok(Range {
            lower: if lower.is_undefined() {
                None
            } else {
                key_of(&lower, context)?
            },
            upper: if upper.is_undefined() {
                None
            } else {
                key_of(&upper, context)?
            },
            lower_open: object.get(js_string!("lowerOpen"), context)?.to_boolean(),
            upper_open: object.get(js_string!("upperOpen"), context)?.to_boolean(),
        });
    }
    Ok(Range::only(require_key(value, context)?))
}

fn make_range(
    context: &mut Context,
    lower: JsValue,
    upper: JsValue,
    lower_open: bool,
    upper_open: bool,
) -> JsResult<JsValue> {
    for bound in [&lower, &upper] {
        if !bound.is_undefined() {
            require_key(bound, context)?;
        }
    }
    let range = with_proto(context, "IDBKeyRange");
    hidden(&range, js_string!("__range"), true, context)?;
    range.set(js_string!("lower"), lower, false, context)?;
    range.set(js_string!("upper"), upper, false, context)?;
    range.set(js_string!("lowerOpen"), lower_open, false, context)?;
    range.set(js_string!("upperOpen"), upper_open, false, context)?;
    Ok(range.into())
}

pub(super) const RANGE_STATICS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("only", 1, |_, args, cx| {
        make_range(cx, arg(args, 0), arg(args, 0), false, false)
    }),
    ("lowerBound", 2, |_, args, cx| {
        make_range(
            cx,
            arg(args, 0),
            JsValue::undefined(),
            arg(args, 1).to_boolean(),
            false,
        )
    }),
    ("upperBound", 2, |_, args, cx| {
        make_range(
            cx,
            JsValue::undefined(),
            arg(args, 0),
            false,
            arg(args, 1).to_boolean(),
        )
    }),
    ("bound", 4, |_, args, cx| {
        let (lower, upper) = (
            require_key(&arg(args, 0), cx)?,
            require_key(&arg(args, 1), cx)?,
        );
        if lower > upper {
            return Err(data_error(
                "The lower bound is greater than the upper bound.",
            ));
        }
        make_range(
            cx,
            arg(args, 0),
            arg(args, 1),
            arg(args, 2).to_boolean(),
            arg(args, 3).to_boolean(),
        )
    }),
];

pub(super) const RANGE_METHODS: &[(&str, usize, NativeFunctionPointer)] =
    &[("includes", 1, |this, args, cx| {
        let range = range_of(this, cx)?;
        let key = require_key(&arg(args, 0), cx)?;
        Ok(range.contains(&key).into())
    })];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_order_as_the_spec_says() {
        let mut keys = vec![
            Key::Array(vec![]),
            Key::String("b".into()),
            Key::Binary(vec![1]),
            Key::Date(5.),
            Key::Number(10.),
            Key::String("a".into()),
            Key::Number(-1.),
        ];
        keys.sort();
        assert_eq!(
            keys,
            [
                Key::Number(-1.),
                Key::Number(10.),
                Key::Date(5.),
                Key::String("a".into()),
                Key::String("b".into()),
                Key::Binary(vec![1]),
                Key::Array(vec![]),
            ]
        );
    }
}

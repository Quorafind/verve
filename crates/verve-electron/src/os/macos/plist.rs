//! Property lists as JSON and back: how a script reads and writes the user's defaults and what a
//! notification carries.

use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSObject, NSString, NSURL};
use serde_json::{Map, Value};

/// `object` as JSON; a date or data, which JSON has not, is the text that describes it.
pub(crate) fn to_json(object: &AnyObject) -> Value {
    if let Some(text) = object.downcast_ref::<NSString>() {
        return Value::String(text.to_string());
    }
    if let Some(number) = object.downcast_ref::<NSNumber>() {
        return number_to_json(number);
    }
    if let Some(list) = object.downcast_ref::<NSArray>() {
        return Value::Array(list.iter().map(|item| to_json(&item)).collect());
    }
    if let Some(table) = object.downcast_ref::<NSDictionary>() {
        let (keys, values) = table.to_vecs();
        let entries = keys.iter().zip(&values).filter_map(|(key, value)| {
            let key = key.downcast_ref::<NSString>()?.to_string();
            Some((key, to_json(value)))
        });
        return Value::Object(entries.collect::<Map<_, _>>());
    }
    if let Some(url) = object.downcast_ref::<NSURL>() {
        let text = url.absoluteString();
        return text.map_or(Value::Null, |text| Value::String(text.to_string()));
    }
    match object.downcast_ref::<NSObject>() {
        Some(other) => Value::String(format!("{other:?}")),
        None => Value::Null,
    }
}

fn number_to_json(number: &NSNumber) -> Value {
    use objc2::encode::Encoding;
    match number.encoding() {
        // A boolean is the one number kept as a `char`.
        Encoding::Char | Encoding::Bool => Value::Bool(number.boolValue()),
        Encoding::Float | Encoding::Double => {
            serde_json::Number::from_f64(number.doubleValue()).map_or(Value::Null, Value::Number)
        }
        Encoding::ULongLong | Encoding::ULong => number.unsignedLongLongValue().into(),
        _ => number.longLongValue().into(),
    }
}

/// `value` as the system keeps it; `None` for `null`, which a property list has no place for. A
/// `null` in a list or a table is left out of it.
pub(crate) fn from_json(value: &Value) -> Option<Retained<AnyObject>> {
    Some(match value {
        Value::Null => return None,
        Value::Bool(on) => Retained::into(NSNumber::new_bool(*on)),
        Value::Number(number) => Retained::into(match (number.as_i64(), number.as_u64()) {
            (Some(whole), _) => NSNumber::new_i64(whole),
            (None, Some(whole)) => NSNumber::new_u64(whole),
            _ => NSNumber::new_f64(number.as_f64().unwrap_or(0.)),
        }),
        Value::String(text) => Retained::into(NSString::from_str(text)),
        Value::Array(items) => {
            let items: Vec<_> = items.iter().filter_map(from_json).collect();
            Retained::into(NSArray::from_retained_slice(&items))
        }
        Value::Object(table) => Retained::into(dictionary(table)),
    })
}

/// A JSON object as a dictionary.
pub(crate) fn dictionary(
    table: &Map<String, Value>,
) -> Retained<NSDictionary<NSString, AnyObject>> {
    let entries = table
        .iter()
        .filter_map(|(key, value)| Some((NSString::from_str(key), from_json(value)?)));
    let (keys, values): (Vec<_>, Vec<_>) = entries.unzip();
    let keys: Vec<&NSString> = keys.iter().map(|key| &**key).collect();
    NSDictionary::from_retained_objects(&keys, &values)
}

/// `table` without what it says of its keys and values.
pub(crate) fn untyped(table: &NSDictionary<NSString, AnyObject>) -> Retained<NSDictionary> {
    // SAFETY: the types are only what this program knows of the same object, whose keys and values
    // are objects either way.
    unsafe { Retained::cast_unchecked(table.retain()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_json_can_say_comes_back_the_same() {
        let value = serde_json::json!({
            "text": "文 ✓", "yes": true, "no": false, "whole": -7, "large": u64::MAX, "part": 1.5,
            "list": [1, "two", [true]], "nested": { "a": { "b": 0 } },
        });
        let object = from_json(&value).expect("an object");
        assert_eq!(to_json(&object), value);
        assert!(from_json(&Value::Null).is_none());
        let sparse = from_json(&serde_json::json!([null, 1])).expect("a list");
        assert_eq!(to_json(&sparse), serde_json::json!([1]));
    }
}

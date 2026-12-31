//! The user's defaults, which `systemPreferences` reads and writes by name and type.
//!
//! An app without a desktop writes only what this process sees: a test leaves no preferences file.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{
    NSDictionary, NSKeyedArchiver, NSMutableDictionary, NSRegistrationDomain, NSString, NSURL,
    NSUserDefaults,
};
use serde_json::{Map, Value};

use super::super::on_desktop;
use super::plist;

/// The default called `name` read as `kind`, as `NSUserDefaults` converts it: a missing number is
/// 0 and a missing text is empty. `None` when there is no such kind.
pub(crate) fn user_default(name: &str, kind: &str) -> Option<Value> {
    let defaults = NSUserDefaults::standardUserDefaults();
    let key = NSString::from_str(name);
    let json = |object: Option<Retained<AnyObject>>| object.map(|object| plist::to_json(&object));
    Some(match kind {
        "string" => {
            let text = defaults.stringForKey(&key);
            Value::String(text.map_or_else(String::new, |text| text.to_string()))
        }
        "boolean" => Value::Bool(defaults.boolForKey(&key)),
        "integer" => defaults.integerForKey(&key).into(),
        "float" => f64::from(defaults.floatForKey(&key)).into(),
        "double" => defaults.doubleForKey(&key).into(),
        "url" => {
            let url = defaults
                .URLForKey(&key)
                .and_then(|url| url.absoluteString());
            Value::String(url.map_or_else(String::new, |url| url.to_string()))
        }
        "array" => {
            let list = defaults.arrayForKey(&key).map(Retained::into);
            json(list).unwrap_or_else(|| Value::Array(Vec::new()))
        }
        "dictionary" => {
            let table = defaults.dictionaryForKey(&key).map(Retained::into);
            json(table).unwrap_or_else(|| Value::Object(Map::new()))
        }
        _ => return None,
    })
}

/// Keeps `value` as `name`; `url` says that a text is an address, which is kept as one.
pub(crate) fn set_user_default(name: &str, value: &Value, url: bool) {
    let object = match value {
        Value::String(text) if url => address(text),
        value => plist::from_json(value),
    };
    let Some(object) = object else { return };
    let key = NSString::from_str(name);
    if on_desktop() {
        let defaults = NSUserDefaults::standardUserDefaults();
        // SAFETY: the object is made of what a property list may hold.
        unsafe { defaults.setObject_forKey(Some(&object), &key) };
    } else {
        edit_registered(|table| table.insert(&*key, &object));
    }
}

/// An address as the defaults keep one, which is what `setURL:forKey:` makes of it: a property
/// list holds no address, and one put there as it is takes the process down.
fn address(text: &str) -> Option<Retained<AnyObject>> {
    let url = NSURL::URLWithString(&NSString::from_str(text))?;
    // SAFETY: an address can be archived.
    let archive = unsafe {
        NSKeyedArchiver::archivedDataWithRootObject_requiringSecureCoding_error(&url, true)
    };
    archive.ok().map(Retained::into)
}

pub(crate) fn remove_user_default(name: &str) {
    let key = NSString::from_str(name);
    if on_desktop() {
        NSUserDefaults::standardUserDefaults().removeObjectForKey(&key);
    } else {
        edit_registered(|table| table.removeObjectForKey(&key));
    }
}

/// `systemPreferences.registerDefaults(defaults)`: what a name is read as while nothing is kept
/// under it, for as long as this process runs.
pub(crate) fn register_defaults(table: &Map<String, Value>) {
    let table = plist::dictionary(table);
    // SAFETY: the values are what a property list may hold.
    unsafe { NSUserDefaults::standardUserDefaults().registerDefaults(&table) };
}

/// Changes the defaults registered for this process, which no file keeps.
fn edit_registered(edit: impl FnOnce(&NSMutableDictionary<NSString, AnyObject>)) {
    let defaults = NSUserDefaults::standardUserDefaults();
    // SAFETY: the domain's name is a constant of the framework.
    let domain = unsafe { NSRegistrationDomain };
    let table =
        NSMutableDictionary::dictionaryWithDictionary(&defaults.volatileDomainForName(domain));
    edit(&table);
    let table: &NSDictionary<NSString, AnyObject> = &table;
    // SAFETY: the domain holds what it held and what `plist` made.
    unsafe { defaults.setVolatileDomain_forName(table, domain) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_default_is_read_as_the_type_it_is_asked_as() {
        const NAME: &str = "VerveTestDefault";
        let read = |kind| user_default(NAME, kind);
        assert_eq!(read("string"), Some("".into()));
        set_user_default(NAME, &serde_json::json!(42), false);
        assert_eq!(read("integer"), Some(42.into()));
        assert_eq!(read("double"), Some(42.0.into()));
        assert_eq!(read("boolean"), Some(true.into()));
        assert_eq!(read("string"), Some("42".into()));
        assert_eq!(read("date"), None);
        let table = serde_json::json!({ "a": [1, "二"], "b": { "c": false } });
        set_user_default(NAME, &table, false);
        assert_eq!(read("dictionary"), Some(table));
        set_user_default(NAME, &"https://example.com/?q=1".into(), true);
        assert_eq!(read("url"), Some("https://example.com/?q=1".into()));
        remove_user_default(NAME);
        assert_eq!(read("array"), Some(serde_json::json!([])));
    }
}

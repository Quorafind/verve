//! The `autocomplete` of a form control as scripts read it: HTML's autofill processing model,
//! which keeps only an attribute naming one autofill field, with its section, its shipping or
//! billing mode and its contact kind before it, and lower-cases what it keeps.

use crate::dom::{Dom, NodeId};

/// What kind of autofill field a token names: it decides the tokens that may come before it,
/// and how many there may be in all.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Category {
    Off,
    Automatic,
    Normal,
    Contact,
    Credential,
}

const NORMAL: &[&str] = &[
    "name",
    "honorific-prefix",
    "given-name",
    "additional-name",
    "family-name",
    "honorific-suffix",
    "nickname",
    "organization-title",
    "username",
    "new-password",
    "current-password",
    "one-time-code",
    "organization",
    "street-address",
    "address-line1",
    "address-line2",
    "address-line3",
    "address-level4",
    "address-level3",
    "address-level2",
    "address-level1",
    "country",
    "country-name",
    "postal-code",
    "cc-name",
    "cc-given-name",
    "cc-additional-name",
    "cc-family-name",
    "cc-number",
    "cc-exp",
    "cc-exp-month",
    "cc-exp-year",
    "cc-csc",
    "cc-type",
    "transaction-currency",
    "transaction-amount",
    "language",
    "bday",
    "bday-day",
    "bday-month",
    "bday-year",
    "sex",
    "url",
    "photo",
];

const CONTACT: &[&str] = &[
    "tel",
    "tel-country-code",
    "tel-national",
    "tel-area-code",
    "tel-local",
    "tel-local-prefix",
    "tel-local-suffix",
    "tel-extension",
    "email",
    "impp",
];

/// The category of the field `token` names, and the most tokens an attribute ending in it may
/// have.
fn category(token: &str) -> Option<(Category, usize)> {
    Some(match token {
        "off" => (Category::Off, 1),
        "on" => (Category::Automatic, 1),
        "webauthn" => (Category::Credential, 5),
        _ if NORMAL.contains(&token) => (Category::Normal, 3),
        _ if CONTACT.contains(&token) => (Category::Contact, 4),
        _ => return None,
    })
}

/// The value the `autocomplete` IDL attribute exposes for the attribute `text` (`None` when
/// there is none), on an element that wears the autofill anchor mantle (a hidden input) or not.
pub(crate) fn exposed(text: Option<&str>, anchor: bool) -> String {
    let text = text.unwrap_or_default().to_ascii_lowercase();
    let tokens: Vec<&str> = text.split_ascii_whitespace().collect();
    read(&tokens, anchor).unwrap_or_default()
}

fn read(tokens: &[&str], anchor: bool) -> Option<String> {
    let mut index = tokens.len().checked_sub(1)?;
    let (mut kind, most) = category(tokens[index])?;
    if tokens.len() > most {
        return None;
    }
    match kind {
        Category::Off | Category::Automatic if anchor => return None,
        Category::Off => return Some("off".to_owned()),
        Category::Automatic => return Some("on".to_owned()),
        _ => {}
    }
    let mut value = vec![tokens[index]];
    if kind == Category::Credential {
        // `webauthn` follows the field a credential is for.
        if index == 0 {
            return Some(value.join(" "));
        }
        index -= 1;
        kind = category(tokens[index])?.0;
        if !matches!(kind, Category::Normal | Category::Contact) {
            return None;
        }
        value.insert(0, tokens[index]);
    }
    if index == 0 {
        return Some(value.join(" "));
    }
    index -= 1;
    if kind == Category::Contact
        && ["home", "work", "mobile", "fax", "pager"].contains(&tokens[index])
    {
        value.insert(0, tokens[index]);
        if index == 0 {
            return Some(value.join(" "));
        }
        index -= 1;
    }
    if ["shipping", "billing"].contains(&tokens[index]) {
        value.insert(0, tokens[index]);
        if index == 0 {
            return Some(value.join(" "));
        }
        index -= 1;
    }
    (index == 0 && tokens[0].starts_with("section-")).then(|| {
        value.insert(0, tokens[0]);
        value.join(" ")
    })
}

impl Dom {
    /// The `autocomplete` of the control `id` as its IDL attribute reads it.
    pub(crate) fn autofill_value(&self, id: NodeId) -> String {
        let anchor = self.get(id).and_then(|n| n.tag()) == Some("input")
            && crate::bind::element::input_type(self, id) == "hidden";
        exposed(self.get_attr(id, "autocomplete").as_deref(), anchor)
    }
}

#[cfg(test)]
mod tests {
    use super::exposed;

    #[test]
    fn only_an_attribute_naming_one_field_is_kept() {
        let read = |text: &str| exposed(Some(text), false);
        assert_eq!(read(" NAME\t"), "name");
        assert_eq!(read("foobar"), "");
        assert_eq!(read("off"), "off");
        assert_eq!(exposed(Some("on"), true), "");
        assert_eq!(read("foo off"), "");
        assert_eq!(read("  section-FOO  bday"), "section-foo bday");
        assert_eq!(read("billing  work  email"), "billing work email");
        assert_eq!(read("billing work name"), "");
        assert_eq!(
            read("  section-LOGIN  shipping work tel webauthn "),
            "section-login shipping work tel webauthn"
        );
        assert_eq!(read("foo section-bar billing work tel webauthn"), "");
        assert_eq!(read("webauthn"), "webauthn");
    }
}

//! Constraint validation, as HTML defines it: which controls are validated at all
//! (`willValidate`), and each way a control's value can fail its constraints (its validity
//! states). Everything but `pattern`, which takes a script's regular expressions, is worked out
//! here from the tree.

use crate::bind::element::input_type;
use crate::controls::input_value::number_of;
use crate::dom::{Dom, NodeId};

/// The validity states of a control: each way its value can fail its constraints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Validity {
    pub value_missing: bool,
    pub type_mismatch: bool,
    pub pattern_mismatch: bool,
    pub too_long: bool,
    pub too_short: bool,
    pub range_underflow: bool,
    pub range_overflow: bool,
    pub step_mismatch: bool,
    pub bad_input: bool,
    pub custom_error: bool,
}

impl Validity {
    /// Whether the control fails none of its constraints.
    pub(crate) fn valid(&self) -> bool {
        self.first_failure().is_none()
    }

    /// The state `ValidityState` calls `name`.
    pub(crate) fn get(&self, name: &str) -> Option<bool> {
        Some(match name {
            "valueMissing" => self.value_missing,
            "typeMismatch" => self.type_mismatch,
            "patternMismatch" => self.pattern_mismatch,
            "tooLong" => self.too_long,
            "tooShort" => self.too_short,
            "rangeUnderflow" => self.range_underflow,
            "rangeOverflow" => self.range_overflow,
            "stepMismatch" => self.step_mismatch,
            "badInput" => self.bad_input,
            "customError" => self.custom_error,
            "valid" => self.valid(),
            _ => return None,
        })
    }

    /// The first constraint the control fails, by its `ValidityState` name.
    pub(crate) fn first_failure(&self) -> Option<&'static str> {
        [
            (self.value_missing, "valueMissing"),
            (self.type_mismatch, "typeMismatch"),
            (self.pattern_mismatch, "patternMismatch"),
            (self.too_long, "tooLong"),
            (self.too_short, "tooShort"),
            (self.range_underflow, "rangeUnderflow"),
            (self.range_overflow, "rangeOverflow"),
            (self.step_mismatch, "stepMismatch"),
            (self.bad_input, "badInput"),
            (self.custom_error, "customError"),
        ]
        .into_iter()
        .find_map(|(failed, name)| failed.then_some(name))
    }
}

/// The input types whose `required` asks for text, which are also those `readonly` applies to.
const TEXT_TYPES: &[&str] = &[
    "text",
    "search",
    "url",
    "tel",
    "email",
    "password",
    "date",
    "month",
    "week",
    "time",
    "datetime-local",
    "number",
];

/// The input types `pattern` applies to.
const PATTERN_TYPES: &[&str] = &["text", "search", "url", "tel", "email", "password"];

/// The input types with `min`, `max` and `step`.
const RANGE_TYPES: &[&str] = &[
    "date",
    "month",
    "week",
    "time",
    "datetime-local",
    "number",
    "range",
];

/// The step a type takes without a `step` attribute, what one step of `step` is in the numbers
/// [`number_of`] gives, and where steps count from without a `min` or a `value`.
fn step_rules(kind: &str) -> (f64, f64, f64) {
    match kind {
        "date" => (1., 86_400_000., 0.),
        // 1970-W01 starts on Monday 29 December 1969.
        "week" => (1., 604_800_000., -259_200_000.),
        "time" | "datetime-local" => (60., 1000., 0.),
        _ => (1., 1., 0.),
    }
}

/// A valid email address: a local part of the characters it may have, `@`, and labels of
/// letters, digits and inner hyphens, 63 at most each, joined by dots.
fn valid_email(text: &str) -> bool {
    const LOCAL: &str = ".!#$%&'*+/=?^_`{|}~-";
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    let label_ok = |label: &str| {
        (1..=63).contains(&label.len())
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    !local.is_empty()
        && local
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || LOCAL.contains(c))
        && domain.split('.').all(label_ok)
}

impl Dom {
    pub(crate) fn tag_is(&self, id: NodeId, tag: &str) -> bool {
        self.get(id).and_then(|n| n.tag()) == Some(tag)
    }

    fn has_attr(&self, id: NodeId, name: &str) -> bool {
        self.get(id).is_some_and(|n| n.attr(name).is_some())
    }

    /// The form a control belongs to: the one its `form` attribute names in its tree, or else
    /// the one it is in.
    pub(crate) fn form_owner(&self, id: NodeId) -> Option<NodeId> {
        // A control in the document with a `form` attribute is owned by the element its tree has
        // first with that id, when that is a form; the empty string is no element's id.
        if let Some(named) = self.get_attr(id, "form")
            && self.is_connected(id)
        {
            if named.is_empty() {
                return None;
            }
            let root = self.root_of(id);
            return self
                .descendants(root)
                .into_iter()
                .find(|n| {
                    self.get(*n).is_some_and(|node| node.is_element())
                        && self.get_attr(*n, "id").as_deref() == Some(&named)
                })
                .filter(|n| self.tag_is(*n, "form"));
        }
        if let Some(form) = self.linked_form(id) {
            return Some(form);
        }
        let mut at = self.parent(id);
        while let Some(node) = at {
            if self.tag_is(node, "form") {
                return Some(node);
            }
            at = self.parent(node);
        }
        None
    }

    /// The controls `form` owns that take part in constraint validation's checks, in tree
    /// order.
    pub(crate) fn form_listed(&self, form: NodeId) -> Vec<NodeId> {
        let root = self.root_of(form);
        self.descendants(root)
            .into_iter()
            .filter(|n| {
                matches!(
                    self.get(*n).and_then(|x| x.tag()),
                    Some(
                        "input"
                            | "select"
                            | "textarea"
                            | "button"
                            | "fieldset"
                            | "output"
                            | "object"
                    )
                ) && self.form_owner(*n) == Some(form)
            })
            .collect()
    }

    /// Whether `id` is a candidate for constraint validation (`willValidate`): a submittable
    /// control that nothing bars — being disabled or read-only, a `<datalist>` around it, or a
    /// type that submits no value of its own.
    pub(crate) fn will_validate(&self, id: NodeId) -> bool {
        let Some(tag) = self.get(id).and_then(|n| n.tag()) else {
            return false;
        };
        let barred = match tag {
            "input" => {
                matches!(input_type(self, id).as_str(), "hidden" | "reset" | "button")
                    || self.has_attr(id, "readonly")
            }
            // A button of no type, or of one it does not know, submits.
            "button" => self.get_attr(id, "type").is_some_and(|kind| {
                kind.eq_ignore_ascii_case("button") || kind.eq_ignore_ascii_case("reset")
            }),
            "textarea" => self.has_attr(id, "readonly"),
            "select" => false,
            _ => return false,
        };
        !barred && !self.is_disabled(id) && !self.in_datalist(id)
    }

    fn in_datalist(&self, id: NodeId) -> bool {
        let mut at = self.parent(id);
        while let Some(node) = at {
            if self.tag_is(node, "datalist") {
                return true;
            }
            at = self.parent(node);
        }
        false
    }

    /// The validity states of `id` but `patternMismatch`, which takes a script: see
    /// [`Dom::pattern_subject`].
    pub(crate) fn validity_states(&self, id: NodeId) -> Validity {
        let mut validity = Validity {
            custom_error: self.custom_validity.get(&id).is_some_and(|m| !m.is_empty()),
            ..Validity::default()
        };
        match self.get(id).and_then(|n| n.tag()) {
            Some("input") => self.input_states(id, &mut validity),
            Some("textarea") => {
                validity.value_missing = self.has_attr(id, "required")
                    && !self.is_disabled(id)
                    && !self.has_attr(id, "readonly")
                    && self.value(id).is_empty();
            }
            Some("select") => validity.value_missing = self.select_missing(id),
            _ => {}
        }
        validity
    }

    fn input_states(&self, id: NodeId, validity: &mut Validity) {
        let kind = input_type(self, id);
        let kind = kind.as_str();
        let value = self.input_value(id);
        let required = self.has_attr(id, "required");
        validity.value_missing = match kind {
            _ if TEXT_TYPES.contains(&kind) => {
                let mutable = !self.is_disabled(id) && !self.has_attr(id, "readonly");
                required && mutable && value.is_empty()
            }
            "checkbox" => required && !self.get(id).is_some_and(|n| n.checked()),
            "radio" => self.radio_group_missing(id),
            "file" => required && self.files.get(&id).is_none_or(Vec::is_empty),
            _ => false,
        };
        if value.is_empty() {
            return;
        }
        validity.type_mismatch = match kind {
            "email" if self.has_attr(id, "multiple") => !value.split(',').all(valid_email),
            "email" => !valid_email(&value),
            "url" => url::Url::parse(&value).is_err(),
            _ => false,
        };
        if !RANGE_TYPES.contains(&kind) {
            return;
        }
        let Some(number) = number_of(kind, &value) else {
            return;
        };
        let bound = |name: &str| (self.get_attr(id, name)).and_then(|text| number_of(kind, &text));
        match (bound("min"), bound("max")) {
            // A time range that wraps past midnight: outside it is between the two.
            (Some(min), Some(max)) if kind == "time" && min > max => {
                let outside = number < min && number > max;
                validity.range_underflow = outside;
                validity.range_overflow = outside;
            }
            (min, max) => {
                validity.range_underflow = min.is_some_and(|min| number < min);
                validity.range_overflow = max.is_some_and(|max| number > max);
            }
        }
        validity.step_mismatch = self.step_mismatch(id, kind, number);
    }

    /// Whether `number` is off the steps `id` allows: a whole number of steps from its base.
    fn step_mismatch(&self, id: NodeId, kind: &str, number: f64) -> bool {
        let Some(step) = self.allowed_step(id, kind) else {
            return false;
        };
        let steps = (number - self.step_base(id, kind)) / step;
        (steps - steps.round()).abs() > 1e-9 * steps.abs().max(1.)
    }

    /// The allowed value step of the input `id` of type `kind`, in the numbers [`number_of`]
    /// gives: its `step`, or the type's default; `None` for `step=any`.
    pub(crate) fn allowed_step(&self, id: NodeId, kind: &str) -> Option<f64> {
        let (default_step, scale, _) = step_rules(kind);
        let step = match self.get_attr(id, "step") {
            Some(step) if step.eq_ignore_ascii_case("any") => return None,
            Some(step) => number_of("number", &step)
                .filter(|step| *step > 0.)
                .unwrap_or(default_step),
            None => default_step,
        };
        Some(step * scale)
    }

    /// Where the steps of the input `id` count from: its `min`, else its `value` attribute, else
    /// the type's default.
    pub(crate) fn step_base(&self, id: NodeId, kind: &str) -> f64 {
        let (_, _, default_base) = step_rules(kind);
        ["min", "value"]
            .into_iter()
            .find_map(|name| {
                self.get_attr(id, name)
                    .and_then(|text| number_of(kind, &text))
            })
            .unwrap_or(default_base)
    }

    /// Whether the radio button `id` is in a group one of which is required and none checked.
    fn radio_group_missing(&self, id: NodeId) -> bool {
        let Some(name) = self.get_attr(id, "name").filter(|n| !n.is_empty()) else {
            return false;
        };
        let owner = self.form_owner(id);
        let root = self.root_of(id);
        let mut group = vec![root];
        group.extend(self.descendants(root));
        let group: Vec<NodeId> = group
            .into_iter()
            .filter(|n| {
                *n == id
                    || (self.tag_is(*n, "input")
                        && input_type(self, *n) == "radio"
                        && self.get_attr(*n, "name").as_deref() == Some(name.as_str())
                        && self.form_owner(*n) == owner)
            })
            .collect();
        group.iter().any(|n| self.has_attr(*n, "required"))
            && !group
                .iter()
                .any(|n| self.get(*n).is_some_and(|n| n.checked()))
    }

    /// Whether a required `<select>` has nothing chosen but its placeholder: no option, or the
    /// empty first option of a drop-down.
    fn select_missing(&self, id: NodeId) -> bool {
        if !self.has_attr(id, "required") {
            return false;
        }
        let Some(chosen) = self.selected_option(id) else {
            return true;
        };
        let drop_down = !self.has_attr(id, "multiple")
            && self
                .get_attr(id, "size")
                .and_then(|size| size.trim().parse::<u32>().ok())
                .is_none_or(|size| size <= 1);
        // The first option, empty, and in no group, can stand for "choose one".
        let in_group = |option: NodeId| {
            let mut at = self.parent(option);
            while let Some(node) = at.filter(|node| *node != id) {
                if self.tag_is(node, "optgroup") {
                    return true;
                }
                at = self.parent(node);
            }
            false
        };
        let placeholder = self
            .options(id)
            .first()
            .copied()
            .filter(|first| !in_group(*first) && self.option_value(*first).is_empty());
        drop_down && placeholder == Some(chosen)
    }

    /// What `pattern` is checked against for `id`: its pattern and the values it must match
    /// whole (each address of a multiple email field), when it has both.
    pub(crate) fn pattern_subject(&self, id: NodeId) -> Option<(String, Vec<String>)> {
        if !self.tag_is(id, "input") {
            return None;
        }
        let kind = input_type(self, id);
        if !PATTERN_TYPES.contains(&kind.as_str()) {
            return None;
        }
        let pattern = self.get_attr(id, "pattern")?;
        let value = self.input_value(id);
        if value.is_empty() {
            return None;
        }
        let values = if kind == "email" && self.has_attr(id, "multiple") {
            value.split(',').map(str::to_owned).collect()
        } else {
            vec![value]
        };
        Some((pattern, values))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_valid_as_html_has_them() {
        assert!(valid_email("a.b+c@example.com"));
        assert!(valid_email("a@b"));
        for wrong in ["a", "@b", "a@", "a@-b", "a@b-", "a@b..c", "a b@c", "a@b_c"] {
            assert!(!valid_email(wrong), "{wrong}");
        }
    }

    #[test]
    fn values_off_their_range_and_steps_are_told() {
        let mut dom = Dom::new();
        let input = dom.create_element("input");
        dom.set_attr(input, "type", "number");
        dom.set_attr(input, "min", "1");
        dom.set_attr(input, "max", "10");
        dom.set_attr(input, "step", "2");
        let states = |dom: &mut Dom, value: &str| {
            dom.set_attr(input, "value", value);
            let v = dom.validity_states(input);
            (v.range_underflow, v.range_overflow, v.step_mismatch)
        };
        assert_eq!(states(&mut dom, "0"), (true, false, true));
        assert_eq!(states(&mut dom, "3"), (false, false, false));
        assert_eq!(states(&mut dom, "4"), (false, false, true));
        assert_eq!(states(&mut dom, "11"), (false, true, false));
        dom.set_attr(input, "type", "time");
        dom.set_attr(input, "min", "22:00");
        dom.set_attr(input, "max", "02:00");
        dom.remove_attr(input, "step");
        assert_eq!(states(&mut dom, "23:00"), (false, false, false));
        assert_eq!(states(&mut dom, "12:00"), (true, true, false));
    }
}

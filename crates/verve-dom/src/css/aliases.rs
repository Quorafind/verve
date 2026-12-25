//! The old names of properties: `-webkit-box-shadow` is `box-shadow`, `grid-gap` is `gap`. A
//! declaration is kept under the property's own name, as Chromium keeps it, so nothing past the
//! parser meets the others (Compatibility §3.2, CSS Box Alignment 3 §8.4).

/// The names that are the property's behind `-webkit-`.
const PREFIXED: &[&str] = &[
    "align-content",
    "align-items",
    "align-self",
    "app-region",
    "appearance",
    "backdrop-filter",
    "backface-visibility",
    "background-clip",
    "background-origin",
    "background-size",
    "border-bottom-left-radius",
    "border-bottom-right-radius",
    "border-radius",
    "border-top-left-radius",
    "border-top-right-radius",
    "box-shadow",
    "box-sizing",
    "clip-path",
    "column-count",
    "column-gap",
    "column-rule",
    "column-rule-color",
    "column-rule-style",
    "column-rule-width",
    "column-span",
    "column-width",
    "columns",
    "filter",
    "flex",
    "flex-basis",
    "flex-direction",
    "flex-flow",
    "flex-grow",
    "flex-shrink",
    "flex-wrap",
    "font-feature-settings",
    "hyphenate-character",
    "justify-content",
    "opacity",
    "order",
    "perspective",
    "perspective-origin",
    "print-color-adjust",
    "shape-image-threshold",
    "shape-margin",
    "shape-outside",
    "text-emphasis",
    "text-emphasis-color",
    "text-emphasis-position",
    "text-emphasis-style",
    "text-size-adjust",
    "user-select",
];

/// The other old names.
const RENAMED: &[(&str, &str)] = &[
    ("-epub-caption-side", "caption-side"),
    ("-epub-text-emphasis", "text-emphasis"),
    ("-epub-text-emphasis-color", "text-emphasis-color"),
    ("-epub-text-emphasis-style", "text-emphasis-style"),
    ("-epub-text-transform", "text-transform"),
    ("-epub-word-break", "word-break"),
    ("-webkit-border-after", "border-block-end"),
    ("-webkit-border-after-color", "border-block-end-color"),
    ("-webkit-border-after-style", "border-block-end-style"),
    ("-webkit-border-after-width", "border-block-end-width"),
    ("-webkit-border-before", "border-block-start"),
    ("-webkit-border-before-color", "border-block-start-color"),
    ("-webkit-border-before-style", "border-block-start-style"),
    ("-webkit-border-before-width", "border-block-start-width"),
    ("-webkit-border-end", "border-inline-end"),
    ("-webkit-border-end-color", "border-inline-end-color"),
    ("-webkit-border-end-style", "border-inline-end-style"),
    ("-webkit-border-end-width", "border-inline-end-width"),
    ("-webkit-border-start", "border-inline-start"),
    ("-webkit-border-start-color", "border-inline-start-color"),
    ("-webkit-border-start-style", "border-inline-start-style"),
    ("-webkit-border-start-width", "border-inline-start-width"),
    ("-webkit-logical-height", "block-size"),
    ("-webkit-logical-width", "inline-size"),
    ("-webkit-margin-after", "margin-block-end"),
    ("-webkit-margin-before", "margin-block-start"),
    ("-webkit-margin-end", "margin-inline-end"),
    ("-webkit-margin-start", "margin-inline-start"),
    ("-webkit-max-logical-height", "max-block-size"),
    ("-webkit-max-logical-width", "max-inline-size"),
    ("-webkit-min-logical-height", "min-block-size"),
    ("-webkit-min-logical-width", "min-inline-size"),
    ("-webkit-padding-after", "padding-block-end"),
    ("-webkit-padding-before", "padding-block-start"),
    ("-webkit-padding-end", "padding-inline-end"),
    ("-webkit-padding-start", "padding-inline-start"),
    ("grid-column-gap", "column-gap"),
    ("grid-gap", "gap"),
    ("grid-row-gap", "row-gap"),
    ("word-wrap", "overflow-wrap"),
];

/// The property's own name for `name`, a lower-case property name.
pub(crate) fn unaliased(name: &str) -> &str {
    if !name.starts_with(['-', 'g', 'w']) || name.starts_with("--") {
        return name;
    }
    if let Some(rest) = name.strip_prefix("-webkit-")
        && (PREFIXED.binary_search(&rest).is_ok()
            || ["mask", "transition", "animation", "transform"]
                .iter()
                .any(|family| rest.starts_with(family)))
    {
        return rest;
    }
    RENAMED
        .binary_search_by_key(&name, |(old, _)| old)
        .map_or(name, |at| RENAMED[at].1)
}

/// The property by whose grammar a declaration of `name` goes: its own name, but for the old
/// `-webkit-mask-composite`, which takes the operators it always had.
pub(crate) fn grammar_name(name: &str) -> &str {
    if name == "-webkit-mask-composite" {
        name
    } else {
        unaliased(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_name_is_the_propertys_own() {
        assert!(PREFIXED.is_sorted());
        assert!(RENAMED.is_sorted_by_key(|(old, _)| old));
        for (old, own) in [
            ("-webkit-box-shadow", "box-shadow"),
            ("-webkit-mask-image", "mask-image"),
            ("-webkit-margin-start", "margin-inline-start"),
            ("grid-gap", "gap"),
            ("word-wrap", "overflow-wrap"),
            ("-webkit-line-clamp", "-webkit-line-clamp"),
            ("--webkit-filter", "--webkit-filter"),
            ("grid-area", "grid-area"),
        ] {
            assert_eq!(unaliased(old), own);
        }
    }
}

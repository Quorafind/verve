//! What a change of one CSS property costs: the table that says how much of a page has to be done
//! again when a computed style moves.
//!
//! Three levels, the highest one of what changed winning: [`Impact::Layout`] (boxes move, so the
//! page is laid out again), [`Impact::Paint`] (boxes stay, what they draw changes) and
//! [`Impact::Composite`] (only how a box is put over the page changes). A property the table does
//! not name is `Layout`, so a property added to the cascade and forgotten here costs time, never
//! a wrong picture. Custom properties are [`Impact::None`]: `var()` is already substituted in the
//! values of the properties that use it, and those say what changed.
//!
//! Text colour and the like are `Layout` here although a browser paints them: what an inline
//! element and a run of text look like is kept in the [`crate::InlineLayout`] of the block that
//! holds them, which is made when the lines are.

/// How much of the page a property's change makes this engine do again.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Impact {
    /// Nothing that is drawn or measured reads it.
    None,
    /// Only how the box is put over the page: `opacity`.
    Composite,
    /// The box's own background, border colour, shadow and outline, and what the pointer does
    /// over it.
    Paint,
    /// Anything else.
    Layout,
}

/// Properties that affect neither layout nor painting (timing/control hints read elsewhere or
/// handled by the animation engine before styles reach layout).
const NONE: &[&str] = &[
    "transition",
    "transition-property",
    "transition-duration",
    "transition-timing-function",
    "transition-delay",
    "transition-behavior",
    "animation",
    "animation-name",
    "animation-duration",
    "animation-timing-function",
    "animation-delay",
    "animation-iteration-count",
    "animation-direction",
    "animation-fill-mode",
    "animation-play-state",
    "touch-action",
    "scroll-behavior",
    "overscroll-behavior",
    "overscroll-behavior-x",
    "overscroll-behavior-y",
];

/// The properties that change only what a box draws, or how the pointer treats it.
///
/// A shorthand's own key is in the style beside its longhands (`background: #eee` makes
/// `background`, `background-position`, `-size`, `-repeat`, `-origin` and `-clip` appear in a style
/// that had none of them), so the shorthands that only set what is here are too: a `:hover` rule
/// that says `background: #eee` is a repaint, not a layout.
const PAINT: &[&str] = &[
    "background",
    "background-attachment",
    "background-clip",
    "background-color",
    "background-image",
    "background-origin",
    "background-position",
    "background-position-x",
    "background-position-y",
    "background-repeat",
    "background-size",
    "mask",
    "mask-clip",
    "mask-composite",
    "mask-image",
    "mask-mode",
    "mask-origin",
    "mask-position",
    "mask-repeat",
    "mask-size",
    "clip-path",
    "-webkit-clip-path",
    "border-color",
    "border-radius",
    "outline",
    "border-top-color",
    "border-right-color",
    "border-bottom-color",
    "border-left-color",
    "border-top-left-radius",
    "border-top-right-radius",
    "border-bottom-right-radius",
    "border-bottom-left-radius",
    "box-shadow",
    "outline-color",
    "outline-style",
    "outline-width",
    "outline-offset",
    "cursor",
    "pointer-events",
    "transform",
    "-webkit-transform",
    "translate",
    "rotate",
    "scale",
    "transform-origin",
    "-webkit-transform-origin",
    "filter",
    "-webkit-filter",
    "backdrop-filter",
    "-webkit-backdrop-filter",
    "mix-blend-mode",
    "isolation",
    "will-change",
    "z-index",
];

impl Impact {
    /// What a change of `property` costs.
    pub fn of(property: &str) -> Impact {
        if property.starts_with("--") || NONE.contains(&property) {
            Impact::None
        } else if property == "opacity" {
            Impact::Composite
        } else if PAINT.contains(&property) {
            Impact::Paint
        } else {
            Impact::Layout
        }
    }

    /// The most a change of any property that differs between two computed styles costs; `None`
    /// when they are the same. A property one has and the other has not differs.
    pub fn between(
        before: Option<&verve_dom::css::Style>,
        after: Option<&verve_dom::css::Style>,
    ) -> Impact {
        let (Some(before), Some(after)) = (before, after) else {
            return if before.is_some() == after.is_some() {
                Impact::None
            } else {
                Impact::Layout
            };
        };
        if std::ptr::eq(before, after) {
            return Impact::None;
        }
        let mut worst = Impact::None;
        before.for_each_plain_diff(after, |name| {
            worst = worst.max(Impact::of(name));
            worst != Impact::Layout
        });
        worst
    }
}

#[cfg(test)]
mod tests {
    use super::Impact;

    #[test]
    fn a_property_costs_what_the_table_says_and_an_unknown_one_costs_a_layout() {
        assert_eq!(Impact::of("--accent"), Impact::None);
        assert_eq!(Impact::of("opacity"), Impact::Composite);
        assert_eq!(Impact::of("background-color"), Impact::Paint);
        assert_eq!(Impact::of("box-shadow"), Impact::Paint);
        assert_eq!(Impact::of("background"), Impact::Paint);
        assert_eq!(Impact::of("background-repeat"), Impact::Paint);
        assert_eq!(Impact::of("border-color"), Impact::Paint);
        assert_eq!(Impact::of("border"), Impact::Layout);
        assert_eq!(Impact::of("width"), Impact::Layout);
        assert_eq!(Impact::of("color"), Impact::Layout);
        assert_eq!(Impact::of("some-new-property"), Impact::Layout);
    }

    #[test]
    fn the_highest_level_of_the_properties_that_moved_wins() {
        assert!(Impact::Composite < Impact::Paint && Impact::Paint < Impact::Layout);
    }
}

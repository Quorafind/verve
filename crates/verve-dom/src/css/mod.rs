//! How a node looks: the stylesheets — the user agent's defaults, the embedder's, every
//! `<style>` element and adopted sheet in the document — cascaded onto the tree in
//! [`crate::dom`].
//!
//! Selectors are the web's (Selectors level 4, less what needs layout): types, `*`, `#id`,
//! `.class`, attributes with every operator and the `i` flag, the descendant, child, next- and
//! subsequent-sibling combinators, `:not()`, `:is()`, `:where()`, `:has()`, the structural
//! pseudo-classes (`:nth-child(2n+1 of S)` and its family), and the state ones — `:hover` and
//! `:active` from the pointer, `:focus`, `:focus-within`, `:checked`, `:disabled`… A
//! pseudo-element (`::before`) is the part of an element a rule is about, styled beside the
//! element and given to the drawer as a [`PseudoBox`]; it matches no element to a query. One
//! that does not parse is `querySelector`'s `SyntaxError`, and a stylesheet's rule that has one
//! is dropped, as a browser drops it.
//!
//! The cascade is origin, importance, `@layer`, specificity and order; the inline style wins
//! over every rule of its importance; the inherited properties come down from the parent;
//! `inherit`, `initial`, `unset` and `revert-layer` are honoured; and `var()` reads custom
//! properties, which inherit like any other — so `var(--text-muted)` follows whatever the
//! document set `--text-muted` to. `@media` is evaluated against the [`Environment`] (the
//! viewport, the colour scheme); `@supports` blocks apply; `@keyframes` are what an
//! animation runs, moved along by [`crate::Document::frame`]; the rest (`@font-face`) is not a
//! rule about a node.
//!
//! What comes out is each property's value as text; turning `12px` into a length and `#fff`
//! into a colour is the drawer's, with [`length`] and [`color`].
//!
//! Who reads which kind of value, and what still reads its own:
//! - numbers, units, lengths, `calc()`, angles and times: `calc` ([`number`], [`length`],
//!   [`length_calc`], [`angle`]);
//! - colours: `color` ([`color`], [`color_with`]), which takes hue angles from `calc`;
//! - transform lists: `transform` ([`transform_list`]), read by verve-layout;
//! - lists, words, functions, quotes and font-family names (`words`, `split_trimmed`,
//!   `call_arguments`, `function_name`, `font_families`, [`unquote`]): `syntax`, which
//!   verve-layout's `value.rs` and `fonts.rs` re-export;
//! - shorthands opened into longhands, and `font`: `shorthand` and `values`;
//! - what moves between two ends: `interpolate`, `easing`, `animate`.
//!
//! Still read elsewhere, on purpose or not reached: `DOMMatrix(string)` composes a transform
//! list in `f64` with its own parser (`bind/platform/dom_geometry.rs`); `interpolate` moves a
//! list as text; the HTML `width`/`height` attribute (`verve-layout/src/props.rs`), an `<input>`'s
//! `line-height` number (`controls.rs`) and an SVG's size attribute (`canvas/image.rs`) are
//! read where they are used; and FontFaceSet strips the quotes of a face's family by hand
//! (`bind/fonts.rs`). Plain numbers are still parsed by their readers, not by [`number`]: the
//! colour channels (`color.rs`), `easing.rs`, `interpolate.rs` (`number`, `measured`), the
//! `font` weight (`values.rs`), `animate.rs`, `shorthand.rs` (`flex`, `animation-iteration-count`),
//! the `resolution` media feature (`media.rs`) and, in verve-layout, `z-index` and `order`
//! (`props.rs`).
//!
//! Lifted from su-editor's Obsidian host (its cascade, `var()` and incremental restyle) with a
//! selector engine of its own.

mod aliases;
mod animate;
mod apply;
mod attr_fn;
mod bloom;
mod boxes;
mod calc;
pub(crate) mod calc_size;
mod cascade;
mod color;
pub(crate) mod color_value;
mod counters;
mod easing;
mod font_units;
mod grammar;
mod hints;
mod if_fn;
mod import;
mod interpolate;
mod layer;
pub(crate) mod layers;
mod logical;
mod media;
mod memory;
pub(crate) mod offset_parent;
mod palette;
mod post;
pub mod profile;
mod pseudo;
mod reach;
mod scope;
pub mod scrollbar;
mod selector;
mod serialize;
mod sharing;
mod sheet;
mod shorthand;
mod style;
mod style_table;
mod styler;
pub(crate) mod supports;
mod syntax;
mod text_transform;
mod transform;
mod validity;
mod values;
mod variables;

pub(crate) use aliases::{grammar_name, unaliased};
pub(crate) use animate::{
    AnimationStore, Direction, Event as AnimationEvent, Fill, Keyframes,
    Outcome as AnimationOutcome, PlayState, Running, Timing,
};
pub use animate::{ScrollAnimSpec, ScrollAxis, ScrollSource, ScrollTimeline};
pub(crate) use calc::specified_math_text;
pub use calc::{LengthCalc, angle, length, length_calc, number};
pub use calc_size::{
    BasisKeyword, CalcSize, CalcSizeBasis, has_calc_size, is_calc_size_property,
    parse as parse_calc_size,
};
pub(crate) use cascade::style_of_part;
pub use cascade::{Computed, Origin, Refreshed, Style, style_of};
pub use color::{color, color_with};
pub(crate) use color_value::{checked as checked_color, is_color};
pub(crate) use easing::Easing;
pub use font_units::{FontQuery, FontUnitProvider, FontUnits};
pub(crate) use font_units::{FontTable, SharedFontTable};
pub(crate) use grammar::checked as checked_grammar;
pub(crate) use import::{ImportScope, imports};
pub(crate) use interpolate::{
    Composite, canonical_hyphenate_limit_chars, computed_shadows, eval_transform_4x4,
    font_stretch_computed, format_mat4, parse_transform_origin_triple,
};
pub(crate) use layer::LayerOrder;
pub(crate) use logical::computed_with as logical_computed;
pub use media::{Environment, MediaQuery};
pub use memory::StyleMemory;
pub(crate) use post::Surroundings;
pub use post::takes_dark;
pub use pseudo::{ContentItem, PseudoBox, PseudoElement, ScrollbarPart};
pub use selector::{MatchContext, Selector, SelectorError, SelectorList};
pub(crate) use serialize::{
    box_sides, computed as computed_text, computed_edge, computed_images, computed_position,
    is_local_or_whole, sides_text, specified as specified_text, with_urls,
};
pub use sheet::{Declaration, FontFaceRule, LinkSheetCache, Sheet, declarations, split_rules};
pub(crate) use sheet::{SheetTargets, scope_selector, valid_float_value, valid_import_scope};
pub use styler::Styler;
pub use supports::property_label;
pub use syntax::{
    call_arguments, font_families, function_name, function_parts, split_slices, split_trimmed,
    unquote, words,
};
pub(crate) use syntax::{family_names, split_important, split_outside, stands_at};
pub use text_transform::{apply_text_transform, full_size_kana, full_width, math_auto};
pub use transform::{Mat4, TransformArgument, TransformFunction, parse_angle_rad, transform_list};
pub(crate) use values::QUIRKS_SHEET;
pub(crate) use values::{
    ROOT_FONT_SIZE, computed_length_value, font_longhands, font_size_px, value_or_initial,
};
pub use values::{USER_AGENT_SHEET, initial_value, is_inherited};
pub(crate) use values::{starts_at_current_color, unset_line_width};
pub(crate) use variables::{custom_value, substitutions_parse};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::Dom;

    fn styler(sheet: &Sheet) -> Styler {
        let document = Dom::new().document;
        Styler::new(
            &[(Origin::Author, sheet, document)],
            &Environment::default(),
        )
    }

    #[test]
    fn rules_cascade_by_specificity_order_and_inheritance() {
        let mut dom = Dom::new();
        let modal = dom.create_element("div");
        dom.set_attr(modal, "class", "modal");
        let title = dom.create_element("div");
        dom.set_attr(title, "class", "modal-title");
        dom.append(dom.body, modal);
        dom.append(modal, title);
        dom.set_style(dom.body, "--text-normal", "#112233");
        let sheet = Sheet::parse(
            "/* c */ .modal { color: var(--text-normal); padding: 4px 8px }
             div { color: red }
             .modal > .modal-title { font-weight: 600 }
             @media (max-width: 10px) { .modal-title { font-size: 20px } }
             @media (min-width: 10px) { .modal-title { font-style: italic } }
             .modal .missing { color: blue }
             .modal-title { color: green !important }
             #nope, .modal-title:not(.other) { text-align: center }",
        );
        let computed = Computed::cascade(&dom, &styler(&sheet));
        assert_eq!(computed.get(modal, "color"), Some("rgb(17, 34, 51)"));
        assert_eq!(computed.get(modal, "padding-left"), Some("8px"));
        assert_eq!(computed.get(title, "color"), Some("rgb(0, 128, 0)"));
        assert_eq!(computed.get(title, "font-weight"), Some("600"));
        assert_eq!(computed.get(title, "font-size"), None);
        assert_eq!(computed.get(title, "font-style"), Some("italic"));
        assert_eq!(computed.get(title, "text-align"), Some("center"));
        assert_eq!(color("#ff000080").unwrap()[3], 128. / 255.);
        assert_eq!(color("rebeccapurple").unwrap()[0], 0x66 as f32 / 255.);
        assert_eq!(length("1.5em", 10.), Some(15.));
    }

    #[test]
    fn selectors_query_the_tree() {
        let mut dom = Dom::new();
        let a = dom.create_element("div");
        dom.set_attr(a, "id", "x");
        let b = dom.create_element("input");
        dom.set_attr(b, "type", "text");
        let c = dom.create_element("p");
        dom.set_attr(c, "data-kind", "lead-in");
        let d = dom.create_element("p");
        dom.append(dom.body, a);
        dom.append(a, b);
        dom.append(a, c);
        dom.append(a, d);
        assert_eq!(dom.query(dom.document, "#x input[type=text]"), Some(b));
        assert_eq!(dom.query(dom.document, "body > div"), Some(a));
        assert_eq!(dom.query(dom.document, "html > input"), None);
        assert_eq!(dom.query_all(dom.document, "div, input").len(), 2);
        assert_eq!(dom.query(dom.document, "input + p"), Some(c));
        assert_eq!(dom.query_all(dom.document, "input ~ p").len(), 2);
        assert_eq!(dom.query(dom.document, "p:nth-child(3)"), Some(d));
        assert_eq!(dom.query(dom.document, "p:last-child"), Some(d));
        assert_eq!(dom.query(dom.document, "p:nth-of-type(1)"), Some(c));
        assert_eq!(dom.query(dom.document, "[data-kind|=lead]"), Some(c));
        assert_eq!(dom.query(dom.document, "[data-kind^='lead']"), Some(c));
        assert_eq!(dom.query(dom.document, "p:not([data-kind])"), Some(d));
        assert_eq!(dom.query(dom.document, "div:has(> input)"), Some(a));
        assert_eq!(dom.query(dom.document, ":is(span, p)"), Some(c));
        assert!(SelectorList::parse("div[").is_err());
        assert!(SelectorList::parse("p:nope").is_err());
        assert!(SelectorList::parse("a::before").is_ok());
        assert_eq!(dom.query(dom.document, ".a\\:b"), None);
    }

    #[test]
    fn media_queries_read_the_environment() {
        let env = Environment {
            width: 500.,
            dark: true,
            ..Environment::default()
        };
        assert!(MediaQuery::new("(max-width: 600px)").matches(&env));
        assert!(!MediaQuery::new("screen and (min-width: 600px)").matches(&env));
        assert!(MediaQuery::new("(prefers-color-scheme: dark)").matches(&env));
        assert!(MediaQuery::new("print, (width < 600px)").matches(&env));
        assert!(!MediaQuery::new("not all and (prefers-color-scheme: dark)").matches(&env));
        assert!(MediaQuery::new("(400px <= width < 600px)").matches(&env));
        assert!(!MediaQuery::new("(500px < width < 600px)").matches(&env));
        assert!(!MediaQuery::new("(100px < width < 400px)").matches(&env));
        assert!(!MediaQuery::new("(400px < width > 600px)").matches(&env));
        // Minified compound queries without spaces around `and`/`or`/`not`, plus invalid lengths.
        let wide = Environment {
            width: 1280.,
            ..Environment::default()
        };
        assert!(MediaQuery::new("(min-width:1100px)and(max-width:1366.9px)").matches(&wide));
        assert!(!MediaQuery::new("(min-width:1701px)and(max-width:2199.9px)").matches(&wide));
        assert!(MediaQuery::new("(max-width:600px)or(min-width:1000px)").matches(&wide));
        assert!(MediaQuery::new("not(min-width:1700px)").matches(&wide));
        assert!(!MediaQuery::new("(min-width: bogus)").matches(&wide));
        assert!(!MediaQuery::new("(min-width: 0%)").matches(&wide));
    }

    #[test]
    fn phase_a1_cascade_supports_nesting_values_and_cjk() {
        assert!(supports::evaluate("(display: grid) and (not (foo: bar))"));
        assert!(!supports::evaluate("(display: grid) and (foo: bar)"));
        assert!(supports::evaluate("selector(:has(> a))"));
        assert!(!supports::evaluate("(display: subgrid)"));
        assert!(supports::evaluate("(grid-template-columns: subgrid)"));
        assert!(!supports::evaluate("(grid-template-columns: masonry)"));
        assert!(supports::evaluate("(top: anchor(bottom))"));
        assert!(!supports::evaluate("(width: anchor-size(width))"));
        assert!(supports::evaluate("(animation-timeline: scroll())"));
        assert!(!supports::evaluate("(animation-timeline: view())"));
        assert!(supports::evaluate("(-webkit-background-clip: text)"));
        assert!(supports::evaluate("(color: oklch(0.6 0.2 30))"));
        assert!(!supports::evaluate("(color: not-a-color)"));
        assert!(supports::evaluate("(opacity: 0.5)"));
        assert!(supports::evaluate("(opacity: 50%)"));
        assert!(!supports::evaluate("(opacity: bogus)"));
        assert!(supports::evaluate("(mix-blend-mode: multiply)"));
        assert!(!supports::evaluate("(mix-blend-mode: bogus)"));
        assert!(supports::evaluate("(z-index: 10)"));
        assert!(!supports::evaluate("(z-index: 1.5)"));

        let mut dom = Dom::new();
        let parent = dom.create_element("div");
        dom.set_attr(parent, "id", "parent");
        let child = dom.create_element("div");
        dom.set_attr(child, "id", "child");
        dom.append(dom.body, parent);
        dom.append(parent, child);
        dom.set_target_fragment(Some("child"));

        let sheet = Sheet::parse(
            r#"
            #parent {
                width: 200px;
                & > #child {
                    color: light-dark(rgb(0, 128, 0), rgb(255, 0, 0));
                    width: calc(100px * sin(90deg));
                    background-color: rgb(from red calc(r * 0.5) g b);
                }
                @media (width >= 1000px) {
                    height: 50px;
                }
            }
            :is(#child, :unknown-future(1)) { margin-top: 12px; }
            #child:target { padding-left: 8px; }
            @supports (not-a-prop: 1px) { #child { width: 999px; } }
            "#,
        );
        let computed = Computed::cascade(&dom, &styler(&sheet));
        assert_eq!(computed.get(parent, "height"), Some("50px"));
        assert_eq!(computed.get(child, "color"), Some("rgb(0, 128, 0)"));
        assert_eq!(computed.get(child, "width"), Some("100px"));
        assert_eq!(
            computed.get(child, "background-color"),
            Some("color(srgb 0.5 0 0)")
        );
        assert_eq!(computed.get(child, "margin-top"), Some("12px"));
        assert_eq!(computed.get(child, "padding-left"), Some("8px"));
    }
}

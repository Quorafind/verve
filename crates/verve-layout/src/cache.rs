//! Per-engine bounded caches of parsed [`BoxProps`] and [`TextStyle`], keyed by shared
//! `Arc<Style>` identity and protected by `Weak<Style>` against ABA address reuse.
//!
//! Full layouts during startup rebuild the whole box tree repeatedly while most nodes keep the
//! exact same interned `Arc<Style>`. Reusing the parsed props and resolved font metrics avoids
//! reparsing dozens of CSS declarations and locking the measurer on every unchanged box.

use std::rc::Rc;
use std::sync::{Arc, Weak};

use verve_dom::css::Style;
use verve_dom::fxhash::FxHashMap;

use crate::grid::Areas;
use crate::inline::style::TextStyle;
use crate::props::{BoxProps, Display};

const MAX_ENTRIES: usize = 2048;

type PropsKey = (usize, Display, bool, bool);
type TextKey = (usize, bool);

struct TextEntry {
    weak: Weak<Style>,
    lang: Option<String>,
    style: Arc<TextStyle>,
}

/// Reusable parsed `BoxProps` and `TextStyle` entries for one `(viewport, root_font_size, fonts)`
/// environment. Cleared whenever any of those three inputs changes.
#[derive(Default)]
pub(crate) struct LayoutCache {
    env: ([u32; 2], u32, u64),
    props: FxHashMap<PropsKey, (Weak<Style>, Rc<BoxProps>)>,
    text: FxHashMap<TextKey, TextEntry>,
}

impl LayoutCache {
    /// Ensures the cache matches the current layout environment; clears stale entries if not.
    pub(crate) fn prepare(&mut self, viewport: (f32, f32), root_font_size: f32, fonts_gen: u64) {
        let env = (
            [viewport.0.to_bits(), viewport.1.to_bits()],
            root_font_size.to_bits(),
            fonts_gen,
        );
        if self.env != env {
            self.props.clear();
            self.text.clear();
            self.env = env;
        }
    }

    /// Returns a shared [`Rc<BoxProps>`] if `style` was already parsed for `(initial, blockify, in_grid)`.
    pub(crate) fn get_props(
        &self,
        style: &Arc<Style>,
        initial: Display,
        blockify: bool,
        in_grid: bool,
    ) -> Option<Rc<BoxProps>> {
        let ptr = Arc::as_ptr(style);
        let (weak, cached) = self
            .props
            .get(&(ptr as usize, initial, blockify, in_grid))?;
        if Weak::as_ptr(weak) == ptr && weak.strong_count() > 0 {
            Some(Rc::clone(cached))
        } else {
            None
        }
    }

    pub(crate) fn insert_props(
        &mut self,
        style: &Arc<Style>,
        initial: Display,
        blockify: bool,
        in_grid: bool,
        props: &Rc<BoxProps>,
    ) {
        if self.props.len() >= MAX_ENTRIES {
            self.props.retain(|_, (weak, _)| weak.strong_count() > 0);
            if self.props.len() >= MAX_ENTRIES {
                self.props.clear();
            }
        }
        let key = (Arc::as_ptr(style) as usize, initial, blockify, in_grid);
        self.props
            .insert(key, (Arc::downgrade(style), Rc::clone(props)));
    }

    /// Returns a shared [`Arc<TextStyle>`] if `style` was already resolved for `(rtl, lang)`.
    pub(crate) fn get_text(
        &self,
        style: &Arc<Style>,
        rtl: bool,
        lang: Option<&str>,
    ) -> Option<Arc<TextStyle>> {
        let ptr = Arc::as_ptr(style);
        let entry = self.text.get(&(ptr as usize, rtl))?;
        if Weak::as_ptr(&entry.weak) == ptr
            && entry.weak.strong_count() > 0
            && entry.lang.as_deref() == lang
        {
            Some(Arc::clone(&entry.style))
        } else {
            None
        }
    }

    pub(crate) fn insert_text(
        &mut self,
        style: &Arc<Style>,
        rtl: bool,
        lang: Option<&str>,
        text_style: &Arc<TextStyle>,
    ) {
        if self.text.len() >= MAX_ENTRIES {
            self.text.retain(|_, entry| entry.weak.strong_count() > 0);
            if self.text.len() >= MAX_ENTRIES {
                self.text.clear();
            }
        }
        self.text.insert(
            (Arc::as_ptr(style) as usize, rtl),
            TextEntry {
                weak: Arc::downgrade(style),
                lang: lang.map(str::to_owned),
                style: Arc::clone(text_style),
            },
        );
    }
}

/// Whether `BoxProps` for `(tag, style, parent_areas)` depends solely on `style` and the cache key,
/// with no dependence on DOM attributes, form-control state, images, base URL or parent direction.
pub(crate) fn is_cacheable_box(
    tag: Option<&str>,
    style: &Style,
    parent_areas: Option<&Areas>,
) -> bool {
    if parent_areas.is_some() {
        return false;
    }
    if matches!(
        tag,
        Some(
            "img"
                | "video"
                | "audio"
                | "canvas"
                | "iframe"
                | "embed"
                | "object"
                | "svg"
                | "slot"
                | "input"
                | "textarea"
                | "select"
                | "progress"
                | "meter"
        )
    ) {
        return false;
    }
    if matches!(
        style.get("float").map(String::as_str),
        Some("inline-start" | "inline-end")
    ) || matches!(
        style.get("clear").map(String::as_str),
        Some("inline-start" | "inline-end")
    ) {
        return false;
    }
    let has_url = |prop: &str| style.get(prop).is_some_and(|value| value.contains("url("));
    !has_url("background-image") && !has_url("mask-image")
}

/// Whether `TextStyle` for `style` depends only on `style`, `rtl` and `lang` (no ancestor walk for
/// relative `font-weight` or inherited relative lengths).
pub(crate) fn is_cacheable_text(style: &Style) -> bool {
    if matches!(
        style.get("font-weight").map(|v| v.trim()),
        Some("bolder" | "lighter")
    ) {
        return false;
    }
    let simple_inherited = |prop: &str, allow_number: bool| match style.get(prop).map(|v| v.trim())
    {
        None | Some("" | "normal" | "0") => true,
        Some(text) if text.ends_with("px") => true,
        Some(text) if allow_number && text.parse::<f32>().is_ok() => true,
        _ => false,
    };
    simple_inherited("line-height", true)
        && simple_inherited("text-indent", false)
        && simple_inherited("letter-spacing", false)
        && simple_inherited("word-spacing", false)
}

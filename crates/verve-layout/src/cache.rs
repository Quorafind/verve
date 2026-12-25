//! Per-engine bounded caches of parsed [`BoxProps`] and [`TextStyle`], keyed by shared
//! `Arc<Style>` identity and protected by `Weak<Style>` against ABA address reuse.
//!
//! Full layouts during startup rebuild the whole box tree repeatedly while most nodes keep the
//! exact same interned `Arc<Style>`. Reusing the parsed props and resolved font metrics avoids
//! reparsing dozens of CSS declarations and locking the measurer on every unchanged box.

use std::rc::Rc;
use std::sync::{Arc, Weak};

use verve_dom::NodeId;
use verve_dom::css::Style;
use verve_dom::fxhash::FxHashMap;

use crate::grid::Areas;
use crate::inline::style::TextStyle;
use crate::layout::Laid;
use crate::props::{BoxProps, Display, ParentFlow};
use crate::tree::{BoxTree, TreeFeatures};

const MAX_ENTRIES: usize = 2048;

type PropsKey = (usize, Display, bool, ParentFlow);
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
    /// Last remembered logical `[inline, block]` content sizes for `contain-intrinsic-size: auto`.
    pub(crate) remembered_sizes: FxHashMap<NodeId, [f32; 2]>,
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

    /// Returns a shared [`Rc<BoxProps>`] if `style` was already parsed for `(initial, blockify, grid)`.
    pub(crate) fn get_props(
        &self,
        style: &Arc<Style>,
        initial: Display,
        blockify: bool,
        grid: ParentFlow,
    ) -> Option<Rc<BoxProps>> {
        let ptr = Arc::as_ptr(style);
        let (weak, cached) = self.props.get(&(ptr as usize, initial, blockify, grid))?;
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
        grid: ParentFlow,
        props: &Rc<BoxProps>,
    ) {
        if self.props.len() >= MAX_ENTRIES {
            self.props.retain(|_, (weak, _)| weak.strong_count() > 0);
            if self.props.len() >= MAX_ENTRIES {
                self.props.clear();
            }
        }
        let key = (Arc::as_ptr(style) as usize, initial, blockify, grid);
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

    /// Updates CSS Sizing 4 §6.2 last remembered sizes after a layout pass. O(1) no-op when no
    /// element uses `contain-intrinsic-size: auto`.
    pub(crate) fn update_remembered_sizes(&mut self, tree: &BoxTree, laid: &Laid) {
        if self.remembered_sizes.is_empty() && !tree.features.has(TreeFeatures::CIS_AUTO) {
            return;
        }
        // Only clear an element's remembered size when it still generates a box and has dropped
        // `contain-intrinsic-size: auto` (temporary `display: none` / `inline` / disconnection
        // within a frame retains the remembered size until ResizeObserver delivery).
        self.remembered_sizes.retain(|&node, _| {
            tree.box_of(node)
                .is_none_or(|idx| tree.boxes[idx].props.has_cis_auto())
        });
        for (idx, b) in tree.boxes.iter().enumerate() {
            if b.anonymous || !b.props.has_cis_auto() {
                continue;
            }
            let (skip_w, skip_h) = b.props.cis_skips();
            if skip_w && skip_h {
                continue;
            }
            // Read raw Taffy padding (without control text-centering `lowering`) so remembered
            // content-box sizes round-trip identically for form controls like `<select>`.
            let (cw, ch) = if let Ok(tl) = tree.taffy.layout(b.taffy) {
                (
                    (tl.size.width
                        - tl.border.left
                        - tl.border.right
                        - tl.padding.left
                        - tl.padding.right)
                        .max(0.),
                    (tl.size.height
                        - tl.border.top
                        - tl.border.bottom
                        - tl.padding.top
                        - tl.padding.bottom)
                        .max(0.),
                )
            } else {
                let [bt, br, bb, bl] = laid.border[idx];
                let [pt, pr, pb, pl] = laid.padding[idx];
                (
                    (laid.size[idx][0] - bl - br - pl - pr).max(0.),
                    (laid.size[idx][1] - bt - bb - pt - pb).max(0.),
                )
            };
            let vert = b.props.is_vertical_writing_mode();
            let (cur_inline, cur_block) = if vert { (ch, cw) } else { (cw, ch) };
            let (skip_inline, skip_block) = if vert {
                (skip_h, skip_w)
            } else {
                (skip_w, skip_h)
            };
            let entry = self
                .remembered_sizes
                .entry(b.node)
                .or_insert([cur_inline, cur_block]);
            if !skip_inline {
                entry[0] = cur_inline;
            }
            if !skip_block {
                entry[1] = cur_block;
            }
        }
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
                | "legend"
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
    // `left` and `right` are sides of the box it is in.
    if style
        .get("justify-self")
        .is_some_and(|value| value.contains("left") || value.contains("right"))
    {
        return false;
    }
    if style
        .get("contain-intrinsic-width")
        .is_some_and(|v| v.contains("auto"))
        || style
            .get("contain-intrinsic-height")
            .is_some_and(|v| v.contains("auto"))
    {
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

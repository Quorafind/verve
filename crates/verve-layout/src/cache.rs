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
use verve_dom::{NodeId, Snapshot};

use crate::grid::Areas;
use crate::inline::style::TextStyle;
use crate::layout::Laid;
use crate::props::{BoxProps, Display, ParentFlow, Position};
use crate::tree::{BoxTree, TreeFeatures};

const MAX_ENTRIES: usize = 2048;

type PropsKey = (usize, Display, bool, ParentFlow);
type TextKey = (usize, bool);

struct StyleSource {
    weak: Weak<Style>,
    resize_safe: bool,
}

impl StyleSource {
    fn new(style: &Arc<Style>) -> Self {
        Self {
            weak: Arc::downgrade(style),
            resize_safe: false,
        }
    }

    fn matches(&self, style: &Arc<Style>) -> bool {
        self.weak.as_ptr() == Arc::as_ptr(style) && self.weak.strong_count() > 0
    }

    // 仅第一次跨尺寸时扫描。保留的 Weak 使原 Arc 不可能被原地改写。
    fn retain_on_resize(&mut self) -> bool {
        if self.resize_safe {
            return self.weak.strong_count() > 0;
        }
        self.resize_safe = self.weak.upgrade().is_some_and(|style| {
            // 包含继承属性。自定义属性已在级联时替换，无需展开整条自定义属性链。
            style
                .plain_iter()
                .all(|(_, value)| resize_safe_value(value))
        });
        self.resize_safe
    }
}

pub(crate) fn resize_safe_value(value: &str) -> bool {
    // 直接检查整个值，覆盖嵌套的 calc、渐变、变换和阴影。容器单位在无容器时
    // 回退到视口。转义、资源引用和未替换的变量保守地留给新布局重新解析。
    let bytes = value.as_bytes();
    let mut has_digit = false;
    for (i, &byte) in bytes.iter().enumerate() {
        let tail = &bytes[i..];
        let starts = |s: &[u8]| {
            tail.get(..s.len())
                .is_some_and(|t| t.eq_ignore_ascii_case(s))
        };
        match byte.to_ascii_lowercase() {
            b'\\' => return false,
            b'0'..=b'9' => has_digit = true,
            b'v' if has_digit || starts(b"var(") => return false,
            b'c' if starts(b"cq") => return false,
            b'u' if starts(b"url(") => return false,
            b'e' if starts(b"env(") => return false,
            b'a' if starts(b"attr(") => return false,
            _ => {}
        }
    }
    true
}

struct TextEntry {
    source: StyleSource,
    lang: Option<String>,
    style: Arc<TextStyle>,
}

/// Parsed entries for one root font size and font generation. Only viewport-independent
/// entries can survive a resize.
#[derive(Default)]
pub(crate) struct LayoutCache {
    env: ([u32; 2], u32, u64),
    props: FxHashMap<PropsKey, (StyleSource, Rc<BoxProps>)>,
    text: FxHashMap<TextKey, TextEntry>,
    /// Last remembered logical `[inline, block]` content sizes for `contain-intrinsic-size: auto`.
    pub(crate) remembered_sizes: FxHashMap<NodeId, [f32; 2]>,
}

impl LayoutCache {
    /// 跨断点时只有自定义属性变化也会生成新 Arc。旧快照还在时核对来源，
    /// 只移动键和弱引用。build 随后照常 prepare，过滤视口单位、绝对定位等。
    pub(crate) fn rebind_viewport(
        &mut self,
        old: &Snapshot,
        new: &Snapshot,
        restyled: &[NodeId],
        fonts_gen: u64,
    ) {
        if restyled.is_empty() {
            return;
        }
        let changed = restyled
            .iter()
            .filter_map(|&id| Some((old.node_style_arc(id)?, new.node_style_arc(id)?)));
        self.rebind_resize(
            [new.viewport.0.to_bits(), new.viewport.1.to_bits()],
            crate::tree::root_font_size(new),
            fonts_gen,
            changed,
        );
    }

    fn rebind_resize<'a>(
        &mut self,
        viewport: [u32; 2],
        root_font_size: f32,
        fonts_gen: u64,
        changed: impl Iterator<Item = (&'a Arc<Style>, &'a Arc<Style>)>,
    ) {
        if self.env.0 == viewport
            || self.env.1 != root_font_size.to_bits()
            || self.env.2 != fonts_gen
            || self.props.is_empty() && self.text.is_empty()
        {
            return;
        }
        let mut targets = FxHashMap::default();
        for (old, new) in changed {
            let ptr = Arc::as_ptr(old) as usize;
            if !Arc::ptr_eq(old, new)
                && !targets.contains_key(&ptr)
                && old.for_each_plain_diff(new, |_| false)
            {
                targets.insert(ptr, (old, new));
            }
        }
        if targets.is_empty() {
            return;
        }
        let rebind = |ptr: usize, source: &mut StyleSource| {
            let Some(&(old, new)) = targets.get(&ptr) else {
                return false;
            };
            if !source.matches(old) {
                return false;
            }
            source.weak = Arc::downgrade(new);
            true
        };
        // 先取出再回填，避免同一条目二次迁移。多对一时保留已有目标。
        let props: Vec<_> = self
            .props
            .extract_if(|key, (source, _)| rebind(key.0, source))
            .collect();
        for (mut key, entry) in props {
            key.0 = entry.0.weak.as_ptr() as usize;
            self.props.entry(key).or_insert(entry);
        }
        let text: Vec<_> = self
            .text
            .extract_if(|key, entry| rebind(key.0, &mut entry.source))
            .collect();
        for (mut key, entry) in text {
            key.0 = entry.source.weak.as_ptr() as usize;
            self.text.entry(key).or_insert(entry);
        }
    }

    /// Ensures the cache matches the current layout environment; clears stale entries if not.
    pub(crate) fn prepare(&mut self, viewport: (f32, f32), root_font_size: f32, fonts_gen: u64) {
        let env = (
            [viewport.0.to_bits(), viewport.1.to_bits()],
            root_font_size.to_bits(),
            fonts_gen,
        );
        if self.env.1 != env.1 || self.env.2 != env.2 {
            self.props.clear();
            self.text.clear();
        } else if self.env.0 != env.0 {
            // 媒体查询可能改变绝对定位包含块的书写方向，进而互换两个对齐轴。
            self.props.retain(|_, (source, props)| {
                props.position != Position::Absolute && source.retain_on_resize()
            });
            self.text.retain(|_, entry| entry.source.retain_on_resize());
        }
        self.env = env;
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
        let (source, cached) = self.props.get(&(ptr as usize, initial, blockify, grid))?;
        if source.matches(style) {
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
            self.props
                .retain(|_, (source, _)| source.weak.strong_count() > 0);
            if self.props.len() >= MAX_ENTRIES {
                self.props.clear();
            }
        }
        let key = (Arc::as_ptr(style) as usize, initial, blockify, grid);
        self.props
            .insert(key, (StyleSource::new(style), Rc::clone(props)));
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
        if entry.source.matches(style) && entry.lang.as_deref() == lang {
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
            self.text
                .retain(|_, entry| entry.source.weak.strong_count() > 0);
            if self.text.len() >= MAX_ENTRIES {
                self.text.clear();
            }
        }
        self.text.insert(
            (Arc::as_ptr(style) as usize, rtl),
            TextEntry {
                source: StyleSource::new(style),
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
    // 非网格包含块的书写方向不在缓存键中，容器查询也能在同一视口中
    // 改变它。绝对定位的自对齐取决于这个方向，不能跨包含块共享。
    if parent_areas.is_some()
        || style.get("position").is_some_and(|pos| {
            Position::parse(pos) == Position::Absolute
                && (style.get("justify-self").is_some() || style.get("align-self").is_some())
        })
    {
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
                | "button"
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

#[cfg(test)]
mod tests {
    use super::*;

    fn style_with(property: &str, value: &str) -> Arc<Style> {
        let mut style = Style::new();
        style.insert(property.to_owned(), value.to_owned());
        Arc::new(style)
    }

    fn get(cache: &LayoutCache, style: &Arc<Style>) -> Option<Rc<BoxProps>> {
        cache.get_props(style, Display::Block, false, ParentFlow::Other)
    }

    fn changed_style(width: &str, color: &str, custom: &str) -> Arc<Style> {
        let mut style = Style::new();
        for (name, value) in [("width", width), ("color", color), ("--unused", custom)] {
            style.insert(name.to_owned(), value.to_owned());
        }
        Arc::new(style)
    }

    #[test]
    fn viewport_resize_rebinds_only_plain_equal_styles() {
        let mut cache = LayoutCache::default();
        let old = changed_style("40px", "red", "a");
        let new = changed_style("40px", "red", "b");
        let props = Rc::new(BoxProps::anonymous());
        cache.prepare((800., 600.), 16., 1);
        cache.insert_props(&old, Display::Block, false, ParentFlow::Other, &props);
        let next = [500_f32.to_bits(), 600_f32.to_bits()];
        for changed in [
            changed_style("80px", "red", "b"),
            changed_style("40px", "blue", "b"),
        ] {
            cache.rebind_resize(next, 16., 1, std::iter::once((&old, &changed)));
            assert!(get(&cache, &changed).is_none());
        }
        for (viewport, root, fonts) in [(cache.env.0, 16., 1), (next, 18., 1), (next, 16., 2)] {
            cache.rebind_resize(viewport, root, fonts, std::iter::once((&old, &new)));
            assert!(get(&cache, &new).is_none());
        }
        cache.rebind_resize(next, 16., 1, [(&old, &old), (&old, &new)].into_iter());
        drop(old);
        cache.prepare((500., 600.), 16., 1);
        assert!(get(&cache, &new).is_some_and(|hit| Rc::ptr_eq(&hit, &props)));
        assert!(get(&cache, &changed_style("40px", "red", "b")).is_none());
        drop(new);
        cache.prepare((501., 600.), 16., 1);
        assert!(cache.props.is_empty());
    }

    #[test]
    fn viewport_resize_rebinding_preserves_target_and_filters_unsafe_values() {
        let mut cache = LayoutCache::default();
        cache.prepare((800., 600.), 16., 1);
        let old = changed_style("40px", "red", "a");
        let other = changed_style("40px", "red", "b");
        let new = changed_style("40px", "red", "c");
        let vw = changed_style("40vw", "red", "a");
        let vw_new = changed_style("40vw", "red", "b");
        let target = Rc::new(BoxProps::anonymous());
        cache.insert_props(&new, Display::Block, false, ParentFlow::Other, &target);
        for style in [&old, &other, &vw] {
            cache.insert_props(
                style,
                Display::Block,
                false,
                ParentFlow::Other,
                &Rc::new(BoxProps::anonymous()),
            );
        }
        cache.rebind_resize(
            [500_f32.to_bits(), 600_f32.to_bits()],
            16.,
            1,
            [(&old, &new), (&other, &new), (&vw, &vw_new)].into_iter(),
        );
        cache.prepare((500., 600.), 16., 1);
        assert_eq!(cache.props.len(), 1);
        assert!(get(&cache, &new).is_some_and(|hit| Rc::ptr_eq(&hit, &target)));
        assert!(get(&cache, &vw_new).is_none());
    }

    #[test]
    fn viewport_resize_preserves_identity_but_not_font_changes() {
        let mut cache = LayoutCache::default();
        let style = style_with("width", "calc(50% - 2rem)");
        let props = Rc::new(BoxProps::anonymous());
        let insert = |cache: &mut LayoutCache| {
            cache.insert_props(&style, Display::Block, false, ParentFlow::Other, &props);
        };
        cache.prepare((800., 600.), 16., 1);
        insert(&mut cache);
        cache.prepare((800., 600.), 16., 1);
        assert!(cache.props.values().all(|(source, _)| !source.resize_safe));
        for viewport in [(500., 600.), (500., 380.), (800., 600.)] {
            cache.prepare(viewport, 16., 1);
            assert!(get(&cache, &style).is_some_and(|hit| Rc::ptr_eq(&hit, &props)));
        }
        assert!(get(&cache, &style_with("width", "calc(50% - 2rem)")).is_none());
        cache.prepare((800., 600.), 18., 1);
        assert!(get(&cache, &style).is_none());
        insert(&mut cache);
        cache.prepare((640., 480.), 18., 2);
        assert!(get(&cache, &style).is_none());
        insert(&mut cache);
        drop(style);
        cache.prepare((640., 481.), 18., 2);
        assert!(cache.props.is_empty());
    }

    #[test]
    fn viewport_resize_drops_context_sensitive_props() {
        let mut cache = LayoutCache::default();
        let absolute = style_with("position", "absolute");
        assert!(!is_cacheable_box(Some("button"), &absolute, None));
        let mut aligned = (*absolute).clone();
        aligned.insert("align-self".into(), "end".into());
        assert!(!is_cacheable_box(Some("i"), &aligned, None));
        let mut props = BoxProps::anonymous();
        props.position = Position::Absolute;
        cache.prepare((720., 480.), 16., 0);
        cache.insert_props(
            &absolute,
            Display::Block,
            false,
            ParentFlow::Other,
            &Rc::new(props),
        );
        cache.prepare((720., 481.), 16., 0);
        assert!(get(&cache, &absolute).is_none());

        for (name, value) in [
            ("transform", "translateX(calc(10% + 1.5sVW))"),
            ("text-shadow", "red 0 1dVh 3px"),
            ("tab-size", "2Lvi"),
            ("font-size", "max(12px, 3vmin)"),
            ("background-image", "linear-gradient(red 2CQMax, blue)"),
            ("width", r"12\76 w"),
            ("filter", "URL(#blur)"),
            ("height", "var(--h)"),
            ("margin-top", "env(safe-area-inset-top)"),
        ] {
            let style = style_with(name, value);
            let mut source = StyleSource::new(&style);
            assert!(!source.retain_on_resize(), "{value}");
        }
    }
}

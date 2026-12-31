//! Inline `<svg>` and SVG pictures: the subtree written out with its computed styles, measured
//! and rasterised with usvg and resvg (the copy GPUI links, with the same features).
//!
//! The layout writes an `<svg>` element as text, sized to its content box, and puts the text in
//! the display list ([`crate::VectorSpec`]); the shell rasterises the text at the window's scale.
//! The same tree gives the boxes of the elements inside, which `getBBox` and
//! `getBoundingClientRect` answer.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
#[cfg(feature = "svg")]
use std::sync::OnceLock;

#[cfg(feature = "svg")]
use resvg::{tiny_skia, usvg};
use verve_dom::dom::Namespace;
use verve_dom::html::qualified_name;
use verve_dom::{Changes, NodeId, NodeKind, Rect, Snapshot};

use crate::display_list::ImageKey;
use crate::images::KIND_BITS;
use crate::incremental_svg::{gradient_transform_only, is_gradient};
use crate::layout::Laid;
use crate::place::Placed;
use crate::tree::BoxTree;

/// The properties of an SVG element that CSS can set and that usvg reads from a `style`
/// attribute. The computed value of each is written onto the element that has it.
const PROPERTIES: &[&str] = &[
    "stop-color",
    "stop-opacity",
    "opacity",
    "mix-blend-mode",
    "isolation",
    "alignment-baseline",
    "baseline-shift",
    "clip-path",
    "mask",
    "mask-type",
    "filter",
    "vector-effect",
];

/// What the layout applies to the picture of the `<svg>` box, so that it is not applied again
/// inside: only the opacity, which it gives the picture as its alpha. A filter, a blend mode, a
/// clip path or a mask on the root is nothing the layout paints, and the drawing applies them
/// (Electron 39.8.10: `<svg style="filter:invert(1)">` over a red rect paints cyan).
const ROOT_SKIPS: &[&str] = &["opacity"];

/// The properties that are inherited by every element in CSS, so that they are written on the
/// root and wherever they differ from the parent's: not on every element, which would beat the
/// presentation attributes of the descendants (Electron 39.8.10: `<div style="fill:red">` over a
/// `<rect fill="blue">` paints blue).
const INHERITED: &[&str] = &[
    "fill",
    "fill-opacity",
    "fill-rule",
    "stroke",
    "stroke-width",
    "stroke-opacity",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-dasharray",
    "stroke-dashoffset",
    "clip-rule",
    "paint-order",
    "shape-rendering",
    "text-anchor",
    "dominant-baseline",
    "marker-start",
    "marker-mid",
    "marker-end",
    "color",
    "visibility",
    "font-family",
    "font-size",
    "font-style",
    "font-weight",
    "font-stretch",
    "letter-spacing",
    "word-spacing",
    "text-rendering",
];

/// An `<svg>` written out.
pub(crate) struct Written {
    pub text: String,
    /// The element each `id` in `text` is.
    pub ids: HashMap<String, NodeId>,
    /// How many ids have been made up: the next one is `__v` and this. Ids are numbered by the
    /// order of the elements, not by their nodes, so that two copies of one icon are one text.
    made: usize,
    /// The `#id` targets of `href`s, in the order met.
    refs: Vec<String>,
    /// Elements are being copied in from outside the drawing: they get no ids of their own.
    in_defs: bool,
    /// None 表示没有外部引用；空列表仍可能有未解析的引用或其他类型的外部定义。
    external_gradients: Option<Vec<NodeId>>,
    /// Reference coordinate size (`viewBox` width/height, or content box size) for CSS `%` transforms.
    view_size: [f32; 2],
    /// Root document font size (px) for `rem` units inside SVG child CSS transforms.
    root_font_size: f32,
}

/// Whether `node` is the outermost `<svg>` of a drawing: the element that is a box of its own.
pub(crate) fn is_root(snapshot: &Snapshot, node: NodeId) -> bool {
    let dom = &snapshot.dom;
    let Some(found) = dom.get(node) else {
        return false;
    };
    found.tag() == Some("svg")
        && found.namespace == Namespace::Svg
        && !dom
            .parent(node)
            .and_then(|parent| dom.get(parent))
            .is_some_and(|parent| parent.namespace == Namespace::Svg)
}

/// The key of an inline SVG's text: the same text is the same picture.
pub(crate) fn key_of(text: &str) -> ImageKey {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    ImageKey(hasher.finish() & !KIND_BITS)
}

/// The `<svg>` at `root` as text, `width` by `height` CSS pixels.
pub(crate) fn write(snapshot: &Snapshot, root: NodeId, size: [f32; 2]) -> Written {
    let view_size = snapshot
        .dom
        .get(root)
        .and_then(|node| node.attr("viewBox").or_else(|| node.attr("viewbox")))
        .and_then(parse_view_box_size)
        .unwrap_or(size);
    let root_font_size = font_size_px(snapshot, snapshot.dom.html, 16.);
    let mut out = Written {
        text: String::new(),
        ids: HashMap::new(),
        made: 0,
        refs: Vec::new(),
        in_defs: false,
        external_gradients: None,
        view_size,
        root_font_size,
    };
    // A `<use>` that points outside the drawing (an icon sprite in a hidden `<svg>`) draws what
    // it points at: the targets are copied in after the content, in a `<defs>`, and so are the
    // targets of those.
    let mut done = std::collections::HashSet::new();
    let mut at = 0;
    let mut tail = String::new();
    element(snapshot, root, Some(size), &mut out);
    let close = out.text.rfind("</").unwrap_or(out.text.len());
    let mut body = out.text.split_off(close);
    out.in_defs = true;
    while at < out.refs.len() {
        let target = out.refs[at].clone();
        at += 1;
        if out.ids.contains_key(&target) || !done.insert(target.clone()) {
            continue;
        }
        out.external_gradients.get_or_insert_default();
        if let Some(node) = find_id(snapshot, &target) {
            let before = std::mem::take(&mut out.text);
            element(snapshot, node, None, &mut out);
            tail.push_str(&std::mem::replace(&mut out.text, before));
        }
    }
    if !tail.is_empty() {
        out.text.push_str("<defs>");
        out.text.push_str(&tail);
        out.text.push_str("</defs>");
    }
    out.text.push_str(&std::mem::take(&mut body));
    out
}

/// The SVG element of the document whose `id` is `id`: the first in tree order, as
/// `getElementById` finds it.
fn find_id(snapshot: &Snapshot, id: &str) -> Option<NodeId> {
    let dom = &snapshot.dom;
    let mut stack = vec![dom.html];
    while let Some(node) = stack.pop() {
        let found = dom.get(node)?;
        if found.attr("id") == Some(id) {
            return (found.namespace == Namespace::Svg).then_some(node);
        }
        stack.extend(dom.children(node).iter().rev().copied());
    }
    None
}

/// The elements whose `href` copies what it points at into the drawing.
fn follows_href(tag: &str) -> bool {
    matches!(
        tag,
        "use" | "feimage" | "textpath" | "mpath" | "lineargradient" | "radialgradient" | "pattern"
    )
}

/// Whether `name` can be an attribute name in the XML usvg reads: a name without a colon, or an
/// `xlink:` or `xml:` one. A name with another prefix has no namespace declared and the whole
/// drawing would not parse; a name with other characters does not parse at all.
fn writable_name(name: &str) -> bool {
    let plain = |part: &str| {
        let mut chars = part.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    match name.split_once(':') {
        None => plain(name),
        Some(("xlink" | "xml", rest)) => plain(rest),
        Some(_) => false,
    }
}

fn element(snapshot: &Snapshot, id: NodeId, size: Option<[f32; 2]>, out: &mut Written) {
    let dom = &snapshot.dom;
    let Some(node) = dom.get(id) else { return };
    match &node.kind {
        NodeKind::Text(text) => escape(text, &mut out.text),
        NodeKind::Element(tag) => {
            if matches!(tag.as_ref(), "style" | "script" | "foreignobject") {
                return;
            }
            let name = qualified_name(dom, id, false);
            // An element of another vocabulary (Inkscape's `sodipodi:namedview`, `rdf:RDF`) has no
            // namespace declared here: it and what is in it would blank the drawing.
            if !writable_name(&name) || name.contains(':') {
                return;
            }
            // 记录实际复制的节点，而不是仅凭字符串 ID 推断消费者；包括嵌套 use/href 链。
            if out.in_defs
                && is_gradient(node)
                && let Some(gradients) = &mut out.external_gradients
            {
                gradients.push(id);
            }
            out.text.push('<');
            out.text.push_str(&name);
            if size.is_some() {
                out.text.push_str(
                    " xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\"",
                );
            }
            attributes(snapshot, id, size, out);
            out.text.push('>');
            for child in dom.flat_children(id) {
                element(snapshot, child, None, out);
            }
            out.text.push_str("</");
            out.text.push_str(&name);
            out.text.push('>');
        }
        _ => {}
    }
}

fn attributes(snapshot: &Snapshot, id: NodeId, size: Option<[f32; 2]>, out: &mut Written) {
    let (css_xform, overrides_xform) = if size.is_none() {
        svg_css_transform(snapshot, id, out)
    } else {
        (None, false)
    };
    let mut attr_xform: Option<String> = None;
    let mut has_id = false;
    for (key, value) in snapshot.dom.attributes(id) {
        let key_lower = key.to_ascii_lowercase();
        if key_lower == "style" || key_lower.starts_with("xmlns") || !writable_name(&key) {
            continue;
        }
        if key_lower == "transform" && (css_xform.is_some() || overrides_xform) {
            attr_xform = Some(value);
            continue;
        }
        if matches!(key_lower.as_str(), "href" | "xlink:href")
            && snapshot
                .dom
                .get(id)
                .and_then(|n| n.tag())
                .is_some_and(follows_href)
            && let Some(target) = value.strip_prefix('#')
        {
            out.refs.push(target.to_owned());
        }
        if matches!(
            key_lower.as_str(),
            "fill"
                | "stroke"
                | "clip-path"
                | "mask"
                | "filter"
                | "marker-start"
                | "marker-mid"
                | "marker-end"
        ) {
            collect_url_refs(&value, &mut out.refs);
        }
        if size.is_some() && matches!(key_lower.as_str(), "width" | "height") {
            continue;
        }
        if key_lower == "id" {
            has_id = true;
            out.ids.insert(value.clone(), id);
        }
        pair(&key, svg_paint_value(&key_lower, &value), &mut out.text);
    }
    if let Some(matrix) = css_xform {
        match attr_xform.filter(|_| !overrides_xform) {
            Some(attr) if !attr.trim().is_empty() => {
                pair("transform", &format!("{matrix} {attr}"), &mut out.text);
            }
            _ => pair("transform", &matrix, &mut out.text),
        }
    }
    if !has_id && !out.in_defs {
        let synthetic = format!("__v{}", out.made);
        out.made += 1;
        pair("id", &synthetic, &mut out.text);
        out.ids.insert(synthetic, id);
    }
    if let Some([width, height]) = size {
        pair("width", &width.to_string(), &mut out.text);
        pair("height", &height.to_string(), &mut out.text);
    }
    let style = computed(snapshot, id, size.is_some());
    if !style.is_empty() {
        collect_url_refs(&style, &mut out.refs);
        pair("style", &style, &mut out.text);
    }
}

fn parse_view_box_size(raw: &str) -> Option<[f32; 2]> {
    let nums: Vec<f32> = raw
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<f32>().ok())
        .collect::<Option<Vec<_>>>()?;
    if nums.len() == 4 && nums[2] > 0. && nums[3] > 0. && nums[2].is_finite() && nums[3].is_finite()
    {
        Some([nums[2], nums[3]])
    } else {
        None
    }
}

fn font_size_px(snapshot: &Snapshot, id: NodeId, fallback: f32) -> f32 {
    let Some(raw) = snapshot.style(id, "font-size") else {
        return fallback;
    };
    let units = crate::value::Units::new(fallback, fallback, snapshot.viewport);
    crate::value::pixels(raw, &units)
        .filter(|px| px.is_finite() && *px > 0.)
        .unwrap_or(fallback)
}

/// Resolves CSS `translate` / `rotate` / `scale` / `transform` + `transform-origin` on an inline
/// SVG descendant into an SVG `matrix(a b c d e f)` string (`usvg` reads `transform` attributes,
/// not CSS `transform` inside `style="..."`). Also reports whether CSS `transform` overrides any
/// SVG presentation `transform` attribute.
fn svg_css_transform(snapshot: &Snapshot, id: NodeId, out: &Written) -> (Option<String>, bool) {
    let translate = snapshot.style(id, "translate");
    let rotate = snapshot.style(id, "rotate");
    let scale = snapshot.style(id, "scale");
    let transform = snapshot.style(id, "transform");
    let overrides_attr = transform.is_some();
    if translate.is_none() && rotate.is_none() && scale.is_none() && transform.is_none() {
        return (None, false);
    }
    let origin = snapshot.style(id, "transform-origin").or(Some("0 0"));
    let font_size = font_size_px(snapshot, id, out.root_font_size);
    let units = crate::value::Units::new(font_size, out.root_font_size, snapshot.viewport);
    let Some(bt) =
        crate::transform::parse_box_transform(translate, rotate, scale, transform, origin, &units)
    else {
        return (None, overrides_attr);
    };
    let aff = bt.resolve_affine(out.view_size[0], out.view_size[1]);
    if aff.is_identity() {
        return (None, overrides_attr);
    }
    let clean = |v: f32| if v.abs() < 1e-6 { 0.0 } else { v };
    let [a, b, c, d, e, f] = aff.m.map(clean);
    (
        Some(format!("matrix({a} {b} {c} {d} {e} {f})")),
        overrides_attr,
    )
}

/// The computed style usvg needs: what CSS set on the element, and the inherited properties
/// where they differ from the parent's.
fn computed(snapshot: &Snapshot, id: NodeId, root: bool) -> String {
    let mut style = String::new();
    let parent = snapshot
        .dom
        .parent(id)
        .filter(|parent| !root && snapshot.dom.get(*parent).is_some());
    for property in PROPERTIES {
        // The layout fades, blends, clips and masks the picture of a box as a whole: the root
        // element does it once, not again inside the drawing.
        if root && ROOT_SKIPS.contains(property) {
            continue;
        }
        if let Some(value) = snapshot.style(id, property)
            && !matches!(value, "" | "normal" | "auto")
        {
            declare(&mut style, property, value);
        }
    }
    let node = snapshot.dom.get(id);
    for property in INHERITED {
        let value = snapshot.style(id, property);
        let before = parent.and_then(|parent| snapshot.style(parent, property));
        let has_attribute = node.is_some_and(|node| node.attr(property).is_some());
        if let Some(value) = value
            && (parent.is_none() || before != Some(value) || has_attribute)
        {
            declare(&mut style, property, value);
        }
    }
    if snapshot.style(id, "display") == Some("none") {
        declare(&mut style, "display", "none");
    }
    style
}

// CSS 关键字不区分大小写，但 usvg 只识别 currentColor。保留实例绑定，
// 仅规范完整的颜色关键字，避免改写 url(#currentcolor) 等引用。
fn svg_paint_value<'a>(property: &str, value: &'a str) -> &'a str {
    if matches!(
        property,
        "fill" | "stroke" | "color" | "stop-color" | "flood-color" | "lighting-color"
    ) && value.trim_ascii().eq_ignore_ascii_case("currentColor")
    {
        "currentColor"
    } else {
        value
    }
}

fn declare(style: &mut String, property: &str, value: &str) {
    style.push_str(property);
    style.push(':');
    style.push_str(svg_paint_value(property, value));
    style.push(';');
}

fn pair(key: &str, value: &str, out: &mut String) {
    out.push(' ');
    out.push_str(key);
    out.push_str("=\"");
    escape(value, out);
    out.push('"');
}

fn escape(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // Not in XML at all: one would fail the whole drawing.
            '\u{1}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' => {}
            c => out.push(c),
        }
    }
}

/// The fonts SVG text is set in: shares the process-wide system `fontdb::Database` from
/// `verve-dom` when available so SVG and canvas do not scan and keep duplicate font databases.
#[cfg(feature = "svg")]
fn fonts() -> Arc<usvg::fontdb::Database> {
    static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    Arc::clone(FONTS.get_or_init(|| {
        if let Some(shared) = verve_dom::canvas::shared_system_fontdb()
            && let Ok(database) = shared.downcast::<usvg::fontdb::Database>()
        {
            return database;
        }
        let mut database = usvg::fontdb::Database::new();
        #[cfg(not(target_arch = "wasm32"))]
        database.load_system_fonts();
        Arc::new(database)
    }))
}

/// The tree of `source`, if it is SVG.
#[cfg(feature = "svg")]
pub fn parse(source: &[u8]) -> Option<usvg::Tree> {
    // A drawing reads nothing from the machine or the network: `<image>` and `feImage` take a
    // `data:` address and no other (Chromium: an http page, and an SVG in an `<img>`, load no
    // file and make no request). The default resolver would `fs::read` any path, UNC ones too.
    let mut options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    };
    if source.windows(5).any(|w| w == b"<text") {
        options.fontdb = fonts();
    }
    usvg::Tree::from_data(source, &options).ok()
}

/// `source` drawn into `width` by `height` device pixels, as straight-alpha BGRA.
#[cfg(feature = "svg")]
pub fn rasterize(source: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let tree = parse(source)?;
    let size = tree.size();
    if size.width() <= 0. || size.height() <= 0. {
        return None;
    }
    let mut pixmap = tiny_skia::Pixmap::new(width, height)?;
    let scale = tiny_skia::Transform::from_scale(
        width as f32 / size.width(),
        height as f32 / size.height(),
    );
    resvg::render(&tree, scale, &mut pixmap.as_mut());
    let mut bytes = pixmap.take();
    verve_dom::canvas::unpremultiply(&mut bytes);
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(bytes)
}

/// Extracts a same-document SVG fragment `#id` from a CSS `url(...)` value (e.g. `url(#clip)`,
/// `url("#clip")`, or `url("<base_url>#clip")`).
pub(crate) fn extract_fragment_id(raw: &str, base_url: &str) -> Option<String> {
    let trimmed = raw.trim();
    let open = trimmed.to_ascii_lowercase().find("url(").map(|i| i + 4)?;
    let rest = &trimmed[open..];
    let close = rest.find(')')?;
    let mut inner = rest[..close].trim();
    if (inner.starts_with('"') && inner.ends_with('"'))
        || (inner.starts_with('\'') && inner.ends_with('\''))
    {
        inner = &inner[1..inner.len() - 1];
    }
    let inner = inner.trim();
    let id = inner.strip_prefix('#').or_else(|| {
        let base_no_hash = base_url.split('#').next().unwrap_or(base_url);
        (!base_no_hash.is_empty())
            .then(|| inner.strip_prefix(base_no_hash)?.strip_prefix('#'))
            .flatten()
    })?;
    (!id.is_empty()).then(|| id.to_owned())
}

/// Scans an SVG attribute or style string for `url(#id)` fragment references and pushes them to
/// `refs` so transitive defs (e.g. gradients inside `<mask>`) are copied into `<defs>`.
fn collect_url_refs(value: &str, refs: &mut Vec<String>) {
    let lower = value.to_ascii_lowercase();
    let mut at = 0usize;
    while let Some(pos) = lower[at..].find("url(") {
        let start = at + pos + 4;
        let Some(end) = value[start..].find(')') else {
            break;
        };
        let mut inner = value[start..start + end].trim();
        if (inner.starts_with('"') && inner.ends_with('"'))
            || (inner.starts_with('\'') && inner.ends_with('\''))
        {
            inner = &inner[1..inner.len() - 1];
        }
        if let Some(id) = inner.trim().strip_prefix('#')
            && !id.is_empty()
        {
            refs.push(id.to_owned());
        }
        at = start + end + 1;
    }
}

/// Serializes a same-document SVG `<defs>` element (`clipPath`, `mask`, or `filter`) together
/// with any transitive SVG defs it references (`href="#..."` or `url(#...)`).
fn write_defs_for(snapshot: &Snapshot, id: &str, expected_tag: &str) -> Option<(NodeId, String)> {
    let node = find_id(snapshot, id)?;
    let tag = snapshot.dom.get(node)?.tag()?;
    if !tag.eq_ignore_ascii_case(expected_tag) {
        return None;
    }
    let root_font_size = font_size_px(snapshot, snapshot.dom.html, 16.);
    let mut out = Written {
        text: String::new(),
        ids: HashMap::new(),
        made: 0,
        refs: Vec::new(),
        in_defs: true,
        external_gradients: None,
        view_size: [100., 100.],
        root_font_size,
    };
    element(snapshot, node, None, &mut out);
    let mut done = HashSet::new();
    done.insert(id.to_owned());
    let mut at = 0;
    while at < out.refs.len() {
        let target = out.refs[at].clone();
        at += 1;
        if !done.insert(target.clone()) {
            continue;
        }
        if let Some(ref_node) = find_id(snapshot, &target) {
            element(snapshot, ref_node, None, &mut out);
        }
    }
    Some((node, format!("<defs>{}</defs>", out.text)))
}

/// Serializes a same-document `<clipPath id="...">` into a `<defs>...</defs>` block.
pub(crate) fn write_clip_path_defs(snapshot: &Snapshot, id: &str) -> Option<String> {
    let (_, defs) = write_defs_for(snapshot, id, "clippath")?;
    Some(defs)
}

/// Serializes a same-document `<mask id="...">` into a `<defs>...</defs>` block, applying an
/// explicit CSS `mask-mode` (`alpha` / `luminance`) override when set.
pub(crate) fn write_mask_defs(snapshot: &Snapshot, id: &str, mask_mode: &str) -> Option<String> {
    let (_, mut defs) = write_defs_for(snapshot, id, "mask")?;
    let override_mode = match mask_mode.trim().to_ascii_lowercase().as_str() {
        "alpha" => Some("alpha"),
        "luminance" => Some("luminance"),
        _ => None,
    };
    if let Some(mode) = override_mode
        && let Some(pos) = defs.find("<mask")
    {
        let insert_at = pos + 5;
        defs.insert_str(insert_at, &format!(" mask-type=\"{mode}\""));
    }
    Some(defs)
}

/// Serializes a same-document `<filter id="...">` into `<defs>...</defs>` and estimates its
/// CSS pixel expansion margin from child filter primitives (`feGaussianBlur`, `feDropShadow`,
/// `feOffset`, `feMorphology`).
pub(crate) fn write_filter_defs(snapshot: &Snapshot, id: &str) -> Option<(String, f32)> {
    let (node, defs) = write_defs_for(snapshot, id, "filter")?;
    let margin = estimate_filter_margin(snapshot, node);
    Some((defs, margin))
}

fn estimate_filter_margin(snapshot: &Snapshot, filter_node: NodeId) -> f32 {
    let mut margin = 0.0_f32;
    let parse_pair = |raw: &str| -> f32 {
        raw.split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter_map(|t| t.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .fold(0.0_f32, |acc, v| acc.max(v.abs()))
    };
    for child in snapshot.dom.flat_children(filter_node) {
        let Some(found) = snapshot.dom.get(child) else {
            continue;
        };
        let Some(tag) = found.tag() else { continue };
        match tag {
            "fegaussianblur" => {
                if let Some(std_dev) = found
                    .attr("stdDeviation")
                    .or_else(|| found.attr("stddeviation"))
                {
                    margin += (parse_pair(std_dev) * 3.).ceil();
                }
            }
            "fedropshadow" => {
                let blur = found
                    .attr("stdDeviation")
                    .or_else(|| found.attr("stddeviation"))
                    .map(parse_pair)
                    .unwrap_or(2.);
                let dx = found.attr("dx").map(parse_pair).unwrap_or(2.);
                let dy = found.attr("dy").map(parse_pair).unwrap_or(2.);
                margin += (blur * 3.).ceil() + dx.max(dy);
            }
            "feoffset" => {
                let dx = found.attr("dx").map(parse_pair).unwrap_or(0.);
                let dy = found.attr("dy").map(parse_pair).unwrap_or(0.);
                margin += dx.max(dy);
            }
            "femorphology" => {
                if let Some(r) = found.attr("radius") {
                    margin += parse_pair(r).ceil();
                }
            }
            _ => {}
        }
    }
    margin.min(128.)
}

/// Rasterizes an SVG document into per-pixel alpha coverage (`0.0..=1.0`) at `width` x `height`
/// device pixels, used for same-document SVG `<clipPath>` evaluation.
#[cfg(feature = "svg")]
pub fn rasterize_svg_alpha(source: &[u8], width: u32, height: u32) -> Option<Vec<f32>> {
    let tree = parse(source)?;
    let size = tree.size();
    if size.width() <= 0. || size.height() <= 0. {
        return None;
    }
    let mut pixmap = tiny_skia::Pixmap::new(width, height)?;
    let scale = tiny_skia::Transform::from_scale(
        width as f32 / size.width(),
        height as f32 / size.height(),
    );
    resvg::render(&tree, scale, &mut pixmap.as_mut());
    Some(
        pixmap
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|px| f32::from(px[3]) / 255.)
            .collect(),
    )
}

/// Applies a same-document SVG `<filter id="...">` (serialized in `defs`) to an offscreen PNG
/// image (`width` x `height` device pixels at `scale`), returning premultiplied RGBA8 pixels.
#[cfg(feature = "svg-images")]
pub fn apply_svg_filter_png(
    png_bytes: Vec<u8>,
    width: u32,
    height: u32,
    id: &str,
    defs: &str,
    scale: f32,
) -> Option<Vec<u8>> {
    if width == 0 || height == 0 {
        return None;
    }
    let scale = if scale.is_finite() && scale > 0. {
        scale
    } else {
        1.
    };
    let css_w = width as f32 / scale;
    let css_h = height as f32 / scale;
    let mut escaped_id = String::new();
    escape(id, &mut escaped_id);
    let svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" \
         width=\"{css_w}\" height=\"{css_h}\" viewBox=\"0 0 {css_w} {css_h}\">\
         {defs}\
         <image x=\"0\" y=\"0\" width=\"{css_w}\" height=\"{css_h}\" \
          preserveAspectRatio=\"none\" href=\"verve-source\" filter=\"url(#{escaped_id})\"/>\
         </svg>"
    );
    let png_arc = Arc::new(png_bytes);
    let options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
            resolve_string: Box::new(move |href, _| {
                if href == "verve-source" {
                    Some(usvg::ImageKind::PNG(Arc::clone(&png_arc)))
                } else {
                    None
                }
            }),
        },
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_data(svg.as_bytes(), &options).ok()?;
    let mut pixmap = tiny_skia::Pixmap::new(width, height)?;
    let xf = tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, xf, &mut pixmap.as_mut());
    Some(pixmap.take())
}

/// The box of each element of `text` that has an `id`, in the drawing's own pixels (its content
/// box's top left is the origin): the fill's bounding box, as `getBBox` answers it. The drawing
/// itself is under `""`.
#[cfg(feature = "svg")]
fn id_boxes(text: &str) -> HashMap<String, Boxes> {
    let mut out = HashMap::new();
    let Some(tree) = parse(text.as_bytes()) else {
        return out;
    };
    let root = tree.root();
    // A drawing with a viewBox is a group that scales its content, without an id of its own: the
    // content is measured in the units inside it.
    let inside = match root.children() {
        [usvg::Node::Group(group)] if group.id().is_empty() => group,
        _ => root,
    };
    let both = Boxes {
        local: rect_of(inside.bounding_box()),
        window: rect_of(root.abs_bounding_box()),
    };
    out.insert(String::new(), both);
    collect(root, &mut out);
    out
}

#[cfg(feature = "svg")]
fn collect(group: &usvg::Group, out: &mut HashMap<String, Boxes>) {
    for child in group.children() {
        if !child.id().is_empty() {
            let both = Boxes {
                local: rect_of(child.bounding_box()),
                window: rect_of(child.abs_bounding_box()),
            };
            out.insert(child.id().to_owned(), both);
        }
        if let usvg::Node::Group(inner) = child {
            collect(inner, out);
        }
    }
}

/// The box of an element of a drawing: in its own coordinates, in the user space of the element
/// (`getBBox`, which leaves out the stroke and the element's own transform), and in the
/// drawing's pixels (what `getBoundingClientRect` answers, moved to the page).
#[derive(Clone, Copy)]
pub(crate) struct Boxes {
    pub local: Rect,
    pub window: Rect,
}

/// The boxes inside drawings, worked out once for each text: its key and the box of each id.
pub(crate) type Cache = HashMap<ImageKey, Arc<HashMap<String, Boxes>>>;

/// Cross-layout cache of serialized inline `<svg>` drawings, keyed by root DOM node.
pub(crate) type DrawingCache = HashMap<NodeId, CachedDrawing>;

/// One cached serialized inline `<svg>` reused across layouts while its subtree, inherited SVG
/// styles, external references, and untransformed content size remain unchanged.
pub(crate) struct CachedDrawing {
    size: [u32; 2],
    external_gradients: Option<Box<[NodeId]>>,
    drawing: Drawing,
}

/// One inline `<svg>` laid out.
#[derive(Clone)]
pub(crate) struct Drawing {
    pub key: ImageKey,
    pub source: Arc<[u8]>,
    /// The boxes of the elements inside, relative to the top left of the content box.
    pub boxes: Arc<[(NodeId, Rect)]>,
    /// What `getBBox` answers for each of them, and for the drawing itself.
    pub bboxes: Arc<[(NodeId, Rect)]>,
}

/// The content box of box `index` when its border box is `rect`.
pub(crate) fn content_box(rect: Rect, laid: &Laid, index: usize) -> Rect {
    let [top, right, bottom, left] = laid.border[index];
    let [pad_top, pad_right, pad_bottom, pad_left] = laid.padding[index];
    Rect::new(
        rect.x + left + pad_left,
        rect.y + top + pad_top,
        rect.width - left - right - pad_left - pad_right,
        rect.height - top - bottom - pad_top - pad_bottom,
    )
}

/// Upper bound on entries retained in [`Cache`] across layouts so temporarily hidden `<svg>` icons
/// are not reparsed by usvg when toggled while keeping cache growth bounded.
const MAX_CACHE: usize = 1024;

/// Invalidates entries in `prior` whose `<svg>` subtree, relevant root styles, inherited ancestor
/// SVG styles, or external `#id` references changed between `old` and `new`.
pub(crate) fn invalidate_drawings(
    prior: &mut DrawingCache,
    old: &Snapshot,
    new: &Snapshot,
    changes: &Changes,
) {
    if prior.is_empty() {
        return;
    }
    if changes.restyled_all || old.base_url != new.base_url {
        prior.clear();
        return;
    }
    let mut ext_id_changed = false;
    for &id in changes.removed.iter().chain(&changes.nodes) {
        if node_touched_svg_id(old, new, id) {
            ext_id_changed = true;
        }
        invalidate_svg_node(prior, old, new, id, false, &mut ext_id_changed);
    }
    let mut dirty_ancestors: HashSet<NodeId> = HashSet::new();
    for &id in &changes.restyled {
        if !invalidate_svg_node(prior, old, new, id, true, &mut ext_id_changed)
            && inherited_style_changed(old, new, id)
        {
            dirty_ancestors.insert(id);
        }
    }
    if ext_id_changed {
        let gradients_only = changes.removed.is_empty()
            && changes.restyled.is_empty()
            && !changes.nodes.is_empty()
            && changes
                .nodes
                .iter()
                .all(|&id| gradient_transform_only(old, new, id));
        prior.retain(|_, cached| {
            cached
                .external_gradients
                .as_deref()
                .is_none_or(|dependencies| {
                    gradients_only
                        && !dependencies.is_empty()
                        && !dependencies.iter().any(|id| changes.nodes.contains(id))
                })
        });
    }
    if !dirty_ancestors.is_empty() {
        prior.retain(|&svg_root, _| {
            let mut at = new.dom.parent(svg_root);
            while let Some(cur) = at {
                if dirty_ancestors.contains(&cur) {
                    return false;
                }
                at = new.dom.parent(cur);
            }
            true
        });
    }
}

fn node_touched_svg_id(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    let (old_node, new_node) = (old.dom.get(id), new.dom.get(id));
    if old_node.and_then(|n| n.attr("id")) != new_node.and_then(|n| n.attr("id"))
        || ((old_node.is_none() || new_node.is_none())
            && (subtree_has_svg_id(old, id) || subtree_has_svg_id(new, id)))
    {
        return true;
    }
    let (Some(before), Some(after)) = (old_node, new_node) else {
        return false;
    };
    if before.children() == after.children() {
        return false;
    }
    after
        .children()
        .iter()
        .any(|c| !before.children().contains(c) && subtree_has_svg_id(new, *c))
        || before
            .children()
            .iter()
            .any(|c| !after.children().contains(c) && subtree_has_svg_id(old, *c))
}

fn invalidate_svg_node(
    prior: &mut DrawingCache,
    old: &Snapshot,
    new: &Snapshot,
    id: NodeId,
    style_only: bool,
    ext_id_changed: &mut bool,
) -> bool {
    let old_svg = old
        .dom
        .get(id)
        .is_some_and(|n| n.namespace == Namespace::Svg);
    let new_svg = new
        .dom
        .get(id)
        .is_some_and(|n| n.namespace == Namespace::Svg);
    if !old_svg && !new_svg {
        return false;
    }
    if is_root(old, id) && is_root(new, id) {
        let changed = if style_only {
            svg_root_style_changed(old, new, id)
        } else {
            !same_svg_root_dom(old, new, id)
        };
        if changed {
            prior.remove(&id);
        }
    } else {
        // 自定义属性继承层变化不会直接影响已解析的 SVG 图形。
        if style_only
            && old
                .node_style(id)
                .zip(new.node_style(id))
                .is_some_and(|(a, b)| a.for_each_plain_diff(b, |_| false))
        {
            return true;
        }
        if let Some(root) = svg_root_of(old, id) {
            prior.remove(&root);
        }
        if let Some(root) = svg_root_of(new, id) {
            prior.remove(&root);
        }
        if has_identified_svg_ancestor(old, id) || has_identified_svg_ancestor(new, id) {
            *ext_id_changed = true;
        }
    }
    true
}

fn svg_root_of(snapshot: &Snapshot, id: NodeId) -> Option<NodeId> {
    let mut at = Some(id);
    let mut root = None;
    while let Some(cur) = at {
        let node = snapshot.dom.get(cur)?;
        if node.namespace != Namespace::Svg {
            break;
        }
        if node.tag() == Some("svg") {
            root = Some(cur);
        }
        at = node.parent();
    }
    root
}

pub(crate) fn has_identified_svg_ancestor(snapshot: &Snapshot, id: NodeId) -> bool {
    let mut at = Some(id);
    while let Some(cur) = at {
        let Some(node) = snapshot.dom.get(cur) else {
            break;
        };
        if node.namespace == Namespace::Svg && node.attr("id").is_some() {
            return true;
        }
        at = node.parent();
    }
    false
}

fn subtree_has_svg_id(snapshot: &Snapshot, id: NodeId) -> bool {
    let mut stack = vec![id];
    while let Some(cur) = stack.pop() {
        let Some(node) = snapshot.dom.get(cur) else {
            continue;
        };
        if node.namespace == Namespace::Svg && node.attr("id").is_some() {
            return true;
        }
        stack.extend(node.children().iter().copied());
    }
    false
}

/// Whether the non-CSS attributes and child list of an `<svg>` root are identical for serialization.
/// Changes to `style`, `class`, `width`, or `height` on the root are handled via computed style
/// and `paint_rect` size checks, so animating `style="transform: ..."` reuses the cached drawing.
fn same_svg_root_dom(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    let (Some(before), Some(after)) = (old.dom.get(id), new.dom.get(id)) else {
        return false;
    };
    if old.dom.flat_children(id) != new.dom.flat_children(id) {
        return false;
    }
    if let (Some(a), Some(b)) = (before.element_data(), after.element_data())
        && Arc::ptr_eq(a, b)
    {
        return true;
    }
    fn relevant(attrs: &[(Arc<str>, Box<str>)]) -> impl Iterator<Item = &(Arc<str>, Box<str>)> {
        attrs.iter().filter(|(k, _)| {
            !k.eq_ignore_ascii_case("style")
                && !k.eq_ignore_ascii_case("class")
                && !k.eq_ignore_ascii_case("width")
                && !k.eq_ignore_ascii_case("height")
        })
    }
    relevant(before.attrs()).eq(relevant(after.attrs()))
}

fn svg_root_style_changed(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    let Some((a, b)) = old.node_style(id).zip(new.node_style(id)) else {
        return true;
    };
    !a.for_each_plain_diff(b, |key| {
        if key == "display" {
            let hidden = |s: &verve_dom::css::Style| s.get(key).is_some_and(|v| v == "none");
            return hidden(a) == hidden(b);
        }
        !INHERITED.contains(&key) && (!PROPERTIES.contains(&key) || ROOT_SKIPS.contains(&key))
    })
}

fn inherited_style_changed(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    // HTML 祖先只会通过这组继承属性改变图形。只遍历真实差异，
    // 避免对每个被容器查询影响的元素都查询两遍所有 SVG 属性。
    old.node_style(id)
        .zip(new.node_style(id))
        .is_none_or(|(a, b)| !a.for_each_plain_diff(b, |key| !INHERITED.contains(&key)))
}

/// The inline SVGs of the page, by box, written at their untransformed layout content size
/// (`placed.paint_rect`). `cache` holds previously measured drawings by XML hash, and `prior`
/// reuses serialized drawings across layouts for unchanged `<svg>` roots.
pub(crate) fn drawings(
    snapshot: &Snapshot,
    tree: &BoxTree,
    laid: &Laid,
    placed: &Placed,
    cache: &mut Cache,
    prior: &mut DrawingCache,
) -> HashMap<usize, Drawing> {
    let mut out = HashMap::new();
    let mut kept = Cache::new();
    let mut live_roots = HashSet::new();
    for (index, found) in tree.boxes.iter().enumerate() {
        if found.anonymous || !is_root(snapshot, found.node) {
            continue;
        }
        // Use the untransformed layout content box (`paint_rect`) rather than `placed.rect` so CSS
        // `transform: scale(...)` animations keep the SVG key stable and never inflate raster size
        // to tens of thousands of pixels (the transform is applied by `PushTransform` at paint time).
        let content = content_box(placed.paint_rect[index], laid, index);
        if content.width <= 0. || content.height <= 0. {
            continue;
        }
        let size_key = [content.width.to_bits(), content.height.to_bits()];
        live_roots.insert(found.node);
        if let Some(cached) = prior.get(&found.node)
            && cached.size == size_key
        {
            if let Some(known) = cache.get(&cached.drawing.key) {
                kept.insert(cached.drawing.key, Arc::clone(known));
            }
            out.insert(index, cached.drawing.clone());
            continue;
        }
        let written = write(snapshot, found.node, [content.width, content.height]);
        let key = key_of(&written.text);
        #[cfg(feature = "svg")]
        let known = cache
            .entry(key)
            .or_insert_with(|| Arc::new(id_boxes(&written.text)))
            .clone();
        #[cfg(feature = "svg")]
        kept.insert(key, Arc::clone(&known));
        #[cfg(feature = "svg")]
        let boxes: Arc<[(NodeId, Rect)]> = written
            .ids
            .iter()
            .filter_map(|(id, node)| Some((*node, known.get(id)?.window)))
            .collect();
        // The drawing itself is measured by `getBBox` alone: its box is the layout's.
        #[cfg(feature = "svg")]
        let bboxes: Arc<[(NodeId, Rect)]> = written
            .ids
            .iter()
            .filter_map(|(id, node)| Some((*node, known.get(id)?.local)))
            .chain(known.get("").map(|both| (found.node, both.local)))
            .collect();
        let drawing = Drawing {
            key,
            source: Arc::from(written.text.into_bytes()),
            #[cfg(feature = "svg")]
            boxes,
            #[cfg(feature = "svg")]
            bboxes,
            #[cfg(not(feature = "svg"))]
            boxes: Arc::default(),
            #[cfg(not(feature = "svg"))]
            bboxes: Arc::default(),
        };
        prior.insert(
            found.node,
            CachedDrawing {
                size: size_key,
                external_gradients: written.external_gradients.map(Vec::into_boxed_slice),
                drawing: drawing.clone(),
            },
        );
        out.insert(index, drawing);
    }
    if cache.len() > MAX_CACHE {
        *cache = kept;
    }
    if prior.len() > MAX_CACHE {
        prior.retain(|root, _| live_roots.contains(root));
    }
    out
}

/// Maps an SVG-local child box from untransformed `paint_rect` content coordinates into the
/// viewport visual content box (`placed.rect`), accounting for CSS scale transforms on `<svg>`.
fn map_to_viewport(laid: &Laid, placed: &Placed, index: usize, rect: Rect) -> Rect {
    let vis = content_box(placed.rect[index], laid, index);
    let paint = content_box(placed.paint_rect[index], laid, index);
    if paint.width > 0. && paint.height > 0. {
        let sx = vis.width / paint.width;
        let sy = vis.height / paint.height;
        Rect::new(
            vis.x + rect.x * sx,
            vis.y + rect.y * sy,
            rect.width * sx,
            rect.height * sy,
        )
    } else {
        Rect::new(rect.x + vis.x, rect.y + vis.y, rect.width, rect.height)
    }
}

/// Viewport border box of a single element inside an inline `<svg>`.
pub(crate) fn client_rect(
    laid: &Laid,
    placed: &Placed,
    drawings: &HashMap<usize, Drawing>,
    node: NodeId,
) -> Option<Rect> {
    drawings.iter().find_map(|(index, drawing)| {
        let (_, rect) = drawing.boxes.iter().find(|(id, _)| *id == node)?;
        Some(map_to_viewport(laid, placed, *index, *rect))
    })
}

/// Local bounding box (`getBBox`) of a single element inside an inline `<svg>`.
pub(crate) fn bbox(drawings: &HashMap<usize, Drawing>, node: NodeId) -> Option<Rect> {
    drawings.values().find_map(|drawing| {
        drawing
            .bboxes
            .iter()
            .find(|(id, _)| *id == node)
            .map(|(_, rect)| *rect)
    })
}

/// The boxes of the elements inside the drawings, in the window: each drawing's boxes moved to
/// where its content box is.
pub(crate) fn client_rects<'a>(
    laid: &'a Laid,
    placed: &'a Placed,
    drawings: &'a HashMap<usize, Drawing>,
) -> impl Iterator<Item = (NodeId, Rect)> + 'a {
    drawings.iter().flat_map(move |(index, drawing)| {
        drawing
            .boxes
            .iter()
            .map(move |(node, rect)| (*node, map_to_viewport(laid, placed, *index, *rect)))
    })
}

#[cfg(feature = "svg")]
fn rect_of(rect: usvg::Rect) -> Rect {
    Rect::new(rect.x(), rect.y(), rect.width(), rect.height())
}

#[cfg(all(test, feature = "svg"))]
mod tests {
    use super::*;

    const DOT: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="4"><rect id="r" width="8" height="4" fill="#ff0000"/></svg>"##;

    #[test]
    fn a_drawing_is_rasterised_to_straight_bgra_at_the_size_asked() {
        let bytes = rasterize(DOT.as_bytes(), 16, 8).expect("drawn");
        assert_eq!(bytes.len(), 16 * 8 * 4);
        // Opaque red, as BGRA, over the whole drawing.
        assert_eq!(&bytes[..4], &[0, 0, 255, 255]);
        assert_eq!(&bytes[bytes.len() - 4..], &[0, 0, 255, 255]);
    }

    #[test]
    fn text_that_is_not_an_svg_does_not_draw() {
        assert!(rasterize(b"not a drawing", 4, 4).is_none());
    }

    #[test]
    fn the_same_text_is_the_same_key_and_never_a_canvas_or_gradient() {
        assert_eq!(key_of(DOT), key_of(DOT));
        assert_ne!(key_of(DOT), key_of("<svg/>"));
        assert_eq!(key_of(DOT).0 & KIND_BITS, 0);
    }

    #[test]
    fn svg_shares_process_system_fontdb_with_canvas() {
        let svg_db = fonts();
        let shared = verve_dom::canvas::shared_system_fontdb()
            .expect("canvas feature is enabled in dev-dependencies")
            .downcast::<usvg::fontdb::Database>()
            .expect("same fontdb::Database type");
        assert!(
            Arc::ptr_eq(&svg_db, &shared),
            "SVG text and canvas text must share one system fontdb::Database instance"
        );
    }
}

#[cfg(all(test, feature = "svg-images"))]
mod reading {
    use super::*;

    // A 1x1 PNG of one opaque red pixel.
    const RED: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240,
        31, 0, 5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    #[test]
    fn an_image_that_names_a_file_draws_nothing() {
        // usvg's default resolver would read the file (a path, or a UNC one); a drawing may name
        // only `data:` pictures.
        let path = std::env::temp_dir().join(format!("verve-svg-image-{}.png", std::process::id()));
        std::fs::write(&path, RED).unwrap();
        let href = path
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="4" height="4"><image href="{href}" xlink:href="{href}" width="4" height="4"/></svg>"#
        );
        let bytes = rasterize(svg.as_bytes(), 4, 4).expect("the drawing parses");
        let _ = std::fs::remove_file(&path);
        assert!(
            bytes.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 0),
            "a file was drawn"
        );
    }
}

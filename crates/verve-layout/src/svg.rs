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
use std::sync::{Arc, OnceLock};

use resvg::{tiny_skia, usvg};
use verve_dom::dom::Namespace;
use verve_dom::html::qualified_name;
use verve_dom::{Changes, NodeId, NodeKind, Rect, Snapshot};

use crate::display_list::ImageKey;
use crate::images::KIND_BITS;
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
    "dominant-baseline",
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
    /// Whether any `<use>` / gradient / pattern copied targets from outside this `<svg>` subtree.
    pub has_external_refs: bool,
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
        has_external_refs: false,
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
        out.has_external_refs = true;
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
        if size.is_some() && matches!(key_lower.as_str(), "width" | "height") {
            continue;
        }
        if key_lower == "id" {
            has_id = true;
            out.ids.insert(value.clone(), id);
        }
        pair(&key, &value, &mut out.text);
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
    for property in INHERITED {
        let value = snapshot.style(id, property);
        let before = parent.and_then(|parent| snapshot.style(parent, property));
        if let Some(value) = value
            && (parent.is_none() || before != Some(value))
        {
            declare(&mut style, property, value);
        }
    }
    if snapshot.style(id, "display") == Some("none") {
        declare(&mut style, "display", "none");
    }
    style
}

fn declare(style: &mut String, property: &str, value: &str) {
    style.push_str(property);
    style.push(':');
    style.push_str(value);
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
    for pixel in bytes.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some(bytes)
}

/// The box of each element of `text` that has an `id`, in the drawing's own pixels (its content
/// box's top left is the origin): the fill's bounding box, as `getBBox` answers it. The drawing
/// itself is under `""`.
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
    has_external_refs: bool,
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
        prior.retain(|_, cached| !cached.has_external_refs);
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

fn has_identified_svg_ancestor(snapshot: &Snapshot, id: NodeId) -> bool {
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
    let (a, b) = (old.styles.style(id), new.styles.style(id));
    if let (Some(a), Some(b)) = (a, b)
        && std::ptr::eq(a, b)
    {
        return false;
    }
    for &prop in PROPERTIES {
        if !ROOT_SKIPS.contains(&prop) && old.style(id, prop) != new.style(id, prop) {
            return true;
        }
    }
    for &prop in INHERITED {
        if old.style(id, prop) != new.style(id, prop) {
            return true;
        }
    }
    (old.style(id, "display") == Some("none")) != (new.style(id, "display") == Some("none"))
}

fn inherited_style_changed(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    let (a, b) = (old.styles.style(id), new.styles.style(id));
    if let (Some(a), Some(b)) = (a, b)
        && std::ptr::eq(a, b)
    {
        return false;
    }
    INHERITED
        .iter()
        .any(|&prop| old.style(id, prop) != new.style(id, prop))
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
        let known = cache
            .entry(key)
            .or_insert_with(|| Arc::new(id_boxes(&written.text)))
            .clone();
        kept.insert(key, Arc::clone(&known));
        let boxes: Arc<[(NodeId, Rect)]> = written
            .ids
            .iter()
            .filter_map(|(id, node)| Some((*node, known.get(id)?.window)))
            .collect();
        // The drawing itself is measured by `getBBox` alone: its box is the layout's.
        let bboxes: Arc<[(NodeId, Rect)]> = written
            .ids
            .iter()
            .filter_map(|(id, node)| Some((*node, known.get(id)?.local)))
            .chain(known.get("").map(|both| (found.node, both.local)))
            .collect();
        let drawing = Drawing {
            key,
            source: Arc::from(written.text.into_bytes()),
            boxes,
            bboxes,
        };
        prior.insert(
            found.node,
            CachedDrawing {
                size: size_key,
                has_external_refs: written.has_external_refs,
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

fn rect_of(rect: usvg::Rect) -> Rect {
    Rect::new(rect.x(), rect.y(), rect.width(), rect.height())
}

#[cfg(test)]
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

#[cfg(test)]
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
            bytes.chunks_exact(4).all(|pixel| pixel[3] == 0),
            "a file was drawn"
        );
    }
}

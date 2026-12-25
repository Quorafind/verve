//! `document.fonts` (`FontFaceSet`) and `FontFace`: the fonts a page adds, their loading state
//! (`unloaded`, `loading`, `loaded`, `error`), `check()` and `load()` by font shorthand, and the
//! `loading`, `loadingdone` and `loadingerror` events.
//!
//! A face lives in Rust (its descriptors, status and the promise `loaded` settles); the object
//! a script holds only reads and writes it. Bytes given to `new FontFace(family, buffer)` are
//! loaded at once. A face given an address asks the host to fetch it when `load()` is called
//! ([`crate::Request::LoadFont`]) and waits in `loading` until the host answers with
//! [`crate::Document::settle_font`].
//!
//! The `@font-face` rules of the page's sheets make faces of their own, which the set lists
//! ahead of those scripts add ([`sync_css_faces`]); such a face loads by itself once text of the
//! document can use it.

use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::sync::Arc;

use boa_engine::{
    Context, JsData, JsObject, JsResult, JsSymbol, JsValue,
    heap::{HeapObj, HeapRefCell, HeapVal},
    js_string,
    object::builtins::JsPromise,
};
use boa_heap::Trace;
use url::Url;
use verve::native::{
    self, arg, function, get, hidden, illegal_constructor, js_text, text_of, type_error,
};

use super::{
    Accessor, Method, WebIdlClass, call_method, constructor_of, dom_error, prototype_of_target,
    webidl_class,
};
use crate::css::{
    FontFaceRule, LayerOrder, Origin, Sheet, call_arguments, split_slices, unquote, words,
};
use crate::dom::NodeId;
use crate::state::{SheetOwner, shared};
use crate::{FaceDescriptors, FontData, FontFaceId, FontOutcome, Request, Slant, stretch_percent};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaceStatus {
    Unloaded,
    Loading,
    Loaded,
    Error,
}

impl FaceStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unloaded => "unloaded",
            Self::Loading => "loading",
            Self::Loaded => "loaded",
            Self::Error => "error",
        }
    }
}

/// Where a face's font comes from.
#[derive(Clone, Debug)]
enum Source {
    /// The address of the first `url()` of the source string.
    Url(String),
    /// Bytes the script gave.
    Bytes,
    /// No source a `@font-face` rule names is one this can load: loading it fails.
    Nothing,
}

/// The descriptors of a `FontFace`, in the order `Face::descriptors` keeps them, each with the
/// value it has unless given.
const DESCRIPTORS: [(&str, &str); 13] = [
    ("family", ""),
    ("style", "normal"),
    ("weight", "normal"),
    ("stretch", "normal"),
    ("unicodeRange", "U+0-10FFFF"),
    ("variant", "normal"),
    ("featureSettings", "normal"),
    ("variationSettings", "normal"),
    ("display", "auto"),
    ("ascentOverride", "normal"),
    ("descentOverride", "normal"),
    ("lineGapOverride", "normal"),
    ("sizeAdjust", "100%"),
];
#[derive(Trace)]
struct Face {
    #[boa_heap(ignore)]
    id: FontFaceId,
    #[boa_heap(ignore)]
    descriptors: Vec<String>,
    #[boa_heap(ignore)]
    status: FaceStatus,
    #[boa_heap(ignore)]
    source: Source,
    /// Whether a `@font-face` rule made it ("CSS-connected"): it is in the set while its rule is,
    /// and a script can neither delete it nor add it again.
    #[boa_heap(ignore)]
    css: bool,
    /// Unpacked font bytes cached once a CSS-connected face loads, so higher-precedence `@layer`
    /// faces can be re-applied deterministically regardless of async fetch completion order.
    #[boa_heap(ignore)]
    bytes: Option<Arc<[u8]>>,
    /// The promise of `loaded`, and what settles it.
    loaded: HeapVal,
    resolve: HeapObj,
    reject: HeapObj,
}
#[derive(Trace, JsData)]
struct FaceData(HeapRefCell<Face>);

/// What `ready` is: a promise already  or one waiting for the fonts loading now.
enum Ready {
    Settled(JsValue),
    Pending { promise: JsValue, resolve: JsValue },
}

impl Default for Ready {
    fn default() -> Self {
        Self::Settled(JsValue::undefined())
    }
}

/// What `document.fonts` holds, kept in the state.
#[derive(Default)]
pub struct Fonts {
    set: Option<JsObject>,
    faces: Vec<JsObject>,
    /// Whether the set said it was loading last: `loading` and `loadingdone` follow its changes.
    loading: bool,
    ready: Ready,
    /// The faces the host was asked to fetch.
    pending: HashMap<FontFaceId, JsObject>,
    /// The faces of the sheets' `@font-face` rules, in the sheets' order.
    css: Vec<CssFace>,
    /// The revision of the document whose text the faces waiting for it were last held up to.
    scanned: Option<u64>,
}

/// A face a `@font-face` rule made, kept while the rule is among the page's.
struct CssFace {
    rule: Arc<FontFaceRule>,
    /// The address the rule's sources are relative to: its sheet's, or the document's.
    base: Url,
    face: JsObject,
    /// The code points it has glyphs for; empty for all of them.
    ranges: Vec<RangeInclusive<u32>>,
}

/// Runs `f` on the face `value` is the object of.
fn with_face<R>(value: &JsValue, f: impl FnOnce(&mut Face) -> R) -> JsResult<R> {
    let object = value.as_object();
    match object.as_ref().and_then(|o| o.downcast_mut::<FaceData>()) {
        Some(data) => Ok(f(&mut data.0.borrow_mut())),
        None => Err(type_error("Illegal invocation")),
    }
}

/// The address of the first `url()` of a `src` string.
fn first_url(source: &str) -> String {
    let rest = source.split_once("url(").map_or("", |(_, rest)| rest);
    let inside = rest.split_once(')').map_or(rest, |(inside, _)| inside);
    inside.trim().trim_matches(['"', '\'']).to_owned()
}

fn construct_face(
    new_target: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let mut descriptors: Vec<String> = DESCRIPTORS.iter().map(|(_, d)| (*d).to_owned()).collect();
    descriptors[0] = text_of(&arg(args, 0), context)?;
    let given = arg(args, 2);
    if given.is_object() {
        for (at, (name, _)) in DESCRIPTORS.iter().enumerate().skip(1) {
            let value = get(&given, name, context)?;
            if !value.is_undefined() {
                descriptors[at] = text_of(&value, context)?;
            }
        }
    }
    let source = match arg(args, 1).as_string() {
        Some(source) => Source::Url(first_url(&source.to_std_string_escaped())),
        None => Source::Bytes,
    };
    let prototype = prototype_of_target(new_target, context)?;
    let bytes = match source {
        Source::Bytes => verve::encoding::bytes_of(&arg(args, 1), context)?.unwrap_or_default(),
        Source::Url(_) | Source::Nothing => Vec::new(),
    };
    let has_bytes = matches!(source, Source::Bytes);
    let object = new_face(context, prototype, descriptors, source, false);
    if has_bytes {
        accept(context, &object, bytes.into())?;
    }
    Ok(object.into())
}

/// A face, not loaded yet, of `descriptors` and its font from `source`; `css` for one a
/// `@font-face` rule made.
fn new_face(
    context: &mut Context,
    prototype: JsObject,
    descriptors: Vec<String>,
    source: Source,
    css: bool,
) -> JsObject {
    let (promise, resolvers) = JsPromise::new_pending(context);
    let id = FontFaceId(shared(context).borrow_mut().id());
    let face = Face {
        id,
        descriptors,
        status: FaceStatus::Unloaded,
        source,
        css,
        bytes: None,
        loaded: HeapVal::from_js_value(promise.into()),
        resolve: HeapObj::from_js_object(resolvers.resolve.into()),
        reject: HeapObj::from_js_object(resolvers.reject.into()),
    };
    let data = FaceData(HeapRefCell::new(face));
    JsObject::from_proto_and_data_in(prototype, data, context.heap_mut())
}

fn is_css(face: &JsObject) -> bool {
    with_face(&face.clone().into(), |f| f.css).unwrap_or(false)
}

// ─── `@font-face` ───────────────────────────────────────────────────────────────────────────

/// The descriptor of `FontFace` (its place in `DESCRIPTORS`) a `@font-face` descriptor sets.
fn descriptor_at(name: &str) -> Option<usize> {
    Some(match name {
        "font-family" => 0,
        "font-style" => 1,
        "font-weight" => 2,
        "font-stretch" | "font-width" => 3,
        "unicode-range" => 4,
        "font-variant" => 5,
        "font-feature-settings" => 6,
        "font-variation-settings" => 7,
        "font-display" => 8,
        "ascent-override" => 9,
        "descent-override" => 10,
        "line-gap-override" => 11,
        "size-adjust" => 12,
        _ => return None,
    })
}

/// The address of the first source of a `src` the text system can read: a TrueType or OpenType
/// font, or one packed as WOFF or WOFF2 ([`crate::woff`]); not EOT or SVG fonts, nor `local()`
/// (an installed font by name). The first `url()` when none says it is one.
fn readable_source(src: &str) -> Option<String> {
    let sources: Vec<(String, Option<String>)> = split_slices(src, |c| c == ',')
        .into_iter()
        .filter_map(|source| {
            let parts = words(source.trim());
            let url = call_arguments(parts.first()?, "url")?;
            let url = unquote(url).unwrap_or_else(|| url.trim().to_owned());
            let format = parts
                .iter()
                .find_map(|part| call_arguments(part, "format"))
                .map(|format| unquote(format).unwrap_or_else(|| format.trim().to_owned()));
            Some((url, format))
        })
        .collect();
    let readable = |(url, format): &&(String, Option<String>)| match format {
        Some(format) => matches!(
            format.to_ascii_lowercase().as_str(),
            "truetype"
                | "opentype"
                | "collection"
                | "truetype-variations"
                | "opentype-variations"
                | "woff"
                | "woff-variations"
                | "woff2"
                | "woff2-variations"
        ),
        None => {
            let path = url.split(['?', '#']).next().unwrap_or_default();
            let extension = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
            !matches!(extension.as_deref(), Some("eot" | "svg" | "svgz"))
        }
    };
    let chosen = sources.iter().find(readable).or_else(|| sources.first());
    chosen.map(|(url, _)| url.clone())
}

/// The code points a `unicode-range` names (`U+0-7F, U+4??`); empty when it names them all, or
/// nothing this reads.
fn unicode_ranges(text: &str) -> Vec<RangeInclusive<u32>> {
    let hex = |text: &str| u32::from_str_radix(text, 16).ok();
    let ranges: Vec<RangeInclusive<u32>> = text
        .split(',')
        .filter_map(|range| {
            let range = range.trim();
            let digits = range
                .strip_prefix("U+")
                .or_else(|| range.strip_prefix("u+"))?;
            let (start, end) = match digits.split_once('-') {
                Some((start, end)) => (hex(start)?, hex(end)?),
                None if digits.contains('?') => (
                    hex(&digits.replace('?', "0"))?,
                    hex(&digits.replace('?', "F"))?,
                ),
                None => (hex(digits)?, hex(digits)?),
            };
            (start <= end).then_some(start..=end)
        })
        .collect();
    if ranges
        .iter()
        .any(|r| *r.start() == 0 && *r.end() >= 0x10_FFFF)
    {
        return Vec::new();
    }
    ranges
}

/// Whether some character of `text` is in `ranges`.
fn in_ranges(text: &str, ranges: &[RangeInclusive<u32>]) -> bool {
    text.chars()
        .any(|c| ranges.iter().any(|range| range.contains(&u32::from(c))))
}

/// The face `rule` makes, its sources relative to `base`.
fn css_face(context: &mut Context, rule: Arc<FontFaceRule>, base: Url) -> CssFace {
    let mut descriptors: Vec<String> = DESCRIPTORS.iter().map(|(_, d)| (*d).to_owned()).collect();
    for (name, value) in rule.descriptors() {
        if let Some(at) = descriptor_at(name) {
            descriptors[at] = value.to_owned();
        }
    }
    let source = rule
        .descriptor("src")
        .and_then(readable_source)
        .and_then(|url| base.join(&url).ok())
        .map_or(Source::Nothing, |url| Source::Url(url.into()));
    let ranges = unicode_ranges(&descriptors[4]);
    let prototype = crate::state::class_prototype(context, "FontFace");
    let face = new_face(context, prototype, descriptors, source, true);
    CssFace {
        rule,
        base,
        face,
        ranges,
    }
}

/// Brings `document.fonts` in line with the `@font-face` rules of the page's sheets: each rule's
/// face is in the set, ahead of those scripts add, while the rule is. A face loads once the page
/// shows the fonts it declares ([`crate::Document::set_font_provider`]) and some text of the
/// document is in its `unicode-range` — as a browser fetches only the faces its text uses, and
/// of a family split by script (Latin, Cyrillic…) the parts it shows.
///
/// It takes the sheets as the last style pass read them: the page's beat runs it. What a script
/// asks of the set reads the `<style>` elements again first ([`read_css_faces`]).
#[allow(clippy::too_many_lines)]
pub fn sync_css_faces(context: &mut Context) -> JsResult<()> {
    let rules: Vec<(Arc<FontFaceRule>, Url)> = {
        let state = shared(context);
        let state = state.borrow();
        let document = state.base_url();
        let sheet_trees: Vec<(NodeId, &Sheet)> =
            state.sheets.iter().map(|r| (r.tree, &r.sheet)).collect();
        let order = LayerOrder::new(&sheet_trees);
        let mut ordinal = 0usize;
        let mut ranked: Vec<((Origin, u32, usize), Arc<FontFaceRule>, Url)> = Vec::new();
        for (sheet_idx, record) in state.sheets.iter().enumerate() {
            let origin = match record.owner {
                SheetOwner::UserAgent => Origin::UserAgent,
                SheetOwner::User(_) => Origin::User,
                _ => Origin::Author,
            };
            let base = record.sheet.base().unwrap_or(&document).clone();
            for rule in record.sheet.font_faces() {
                let place = order.place(sheet_idx, rule.layer());
                ranked.push(((origin, place, ordinal), Arc::clone(rule), base.clone()));
                ordinal += 1;
            }
        }
        ranked.sort_by_key(|(key, _, _)| *key);
        ranked
            .into_iter()
            .map(|(_, rule, base)| (rule, base))
            .collect()
    };
    let mut old = std::mem::take(&mut shared(context).borrow_mut().fonts.css);
    let same = old.len() == rules.len()
        && old
            .iter()
            .zip(&rules)
            .all(|(face, (rule, base))| Arc::ptr_eq(&face.rule, rule) && face.base == *base);
    let mut added = false;
    let css = if same {
        old
    } else {
        // A rule read again (its sheet's text changed elsewhere) keeps its face.
        let mut kept = Vec::with_capacity(rules.len());
        for (rule, base) in rules {
            match old
                .iter()
                .position(|face| *face.rule == *rule && face.base == base)
            {
                Some(at) => kept.push(old.remove(at)),
                None => {
                    kept.push(css_face(context, rule, base));
                    added = true;
                }
            }
        }
        let faces: Vec<JsObject> = kept.iter().map(|css| css.face.clone()).collect();
        let state = shared(context);
        let set = &mut state.borrow_mut().fonts.faces;
        set.retain(|face| !is_css(face));
        set.splice(0..0, faces);
        kept
    };
    let unloaded: Vec<(JsObject, Vec<RangeInclusive<u32>>)> = css
        .iter()
        .filter(|css| with_face(&css.face.clone().into(), |f| f.status) == Ok(FaceStatus::Unloaded))
        .map(|css| (css.face.clone(), css.ranges.clone()))
        .collect();
    let (shows, revision) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.fonts.css = css;
        (state.font_hook.is_some(), state.dom.revision)
    };
    if !same {
        reapply_loaded_css_faces(context, None);
        refresh(context, false)?;
    }
    if !shows || unloaded.is_empty() {
        return Ok(());
    }
    // The document's text is read again only when it changed, or a face is new.
    let reread = added || shared(context).borrow().fonts.scanned != Some(revision);
    let mut text: Option<String> = None;
    for (face, ranges) in unloaded {
        let wanted = ranges.is_empty()
            || reread
                && in_ranges(
                    text.get_or_insert_with(|| {
                        let state = shared(context);
                        let state = state.borrow();
                        state.dom.text_content(state.dom.document)
                    }),
                    &ranges,
                );
        if wanted {
            load_face(context, &face)?;
        }
    }
    if reread {
        shared(context).borrow_mut().fonts.scanned = Some(revision);
    }
    Ok(())
}

/// [`sync_css_faces`] with the `<style>` elements read again first, so that a rule a script has
/// just added is among the set's when the script asks of it.
fn read_css_faces(context: &mut Context) -> JsResult<()> {
    shared(context).borrow_mut().read_style_elements();
    sync_css_faces(context)
}

/// `document.fonts`, its faces brought in line with the sheets' `@font-face` rules first.
pub fn document_fonts(context: &mut Context) -> JsResult<JsValue> {
    read_css_faces(context)?;
    font_set(context)
}

/// A face's loading ended: its `status` and `loaded` follow, and so does the set's.
fn settle(context: &mut Context, face: &JsObject, outcome: FontOutcome) -> JsResult<()> {
    let ok = outcome == FontOutcome::Loaded;
    let hook = with_face(&face.clone().into(), |f| {
        f.status = if ok {
            FaceStatus::Loaded
        } else {
            FaceStatus::Error
        };
        if ok {
            f.resolve.to_js_object()
        } else {
            f.reject.to_js_object()
        }
    })?;
    let result: JsValue = if ok {
        face.clone().into()
    } else {
        dom_error(context, "A network error occurred.", "NetworkError").into_opaque(context)?
    };
    hook.call(&JsValue::undefined(), &[result], context)?;
    refresh(context, !ok)
}

/// Re-applies already-loaded CSS `@font-face` entries to the host `font_hook` in cascade order
/// (lowest to highest `@layer` precedence). When `after` is `Some((face, family_lower))`, only
/// higher-precedence loaded faces of the same family are re-applied so a late-arriving lower-layer
/// fetch cannot clobber a higher-layer face without adding redundant hook calls on normal loads.
fn reapply_loaded_css_faces(context: &Context, after: Option<(&JsObject, &str)>) {
    let Some(hook) = shared(context).borrow().font_hook.clone() else {
        return;
    };
    let to_apply: Vec<FontData> = {
        let state = shared(context);
        let state = state.borrow();
        let css = &state.fonts.css;
        let start = match after {
            Some((face, _)) => match css.iter().position(|c| c.face == *face) {
                Some(pos) => pos + 1,
                None => return,
            },
            None => 0,
        };
        let family_filter = after.map(|(_, family)| family);
        css[start..]
            .iter()
            .filter_map(|entry| {
                with_face(&entry.face.clone().into(), |f| {
                    let bytes = f.bytes.as_ref()?;
                    let data = font_data(&f.descriptors, Arc::clone(bytes));
                    if family_filter.is_some_and(|want| !data.family.eq_ignore_ascii_case(want)) {
                        return None;
                    }
                    Some(data)
                })
                .ok()
                .flatten()
            })
            .collect()
    };
    if to_apply.is_empty() {
        return;
    }
    for data in to_apply {
        let _ = hook(data);
    }
    shared(context).borrow_mut().fonts_changed();
}

/// A face's bytes are in: a WOFF or WOFF2 file is unpacked, the page's text takes the font if it
/// can (see [`crate::Document::set_font_provider`]), and the face loads or fails by its answer.
/// The layout is stale after a font it uses.
fn accept(context: &mut Context, face: &JsObject, bytes: Arc<[u8]>) -> JsResult<()> {
    let Ok(unpacked) = crate::woff::unpack(bytes) else {
        return settle(context, face, FontOutcome::Failed);
    };
    let (data, css_face) = with_face(&face.clone().into(), |f| {
        (font_data(&f.descriptors, Arc::clone(&unpacked)), f.css)
    })?;
    let family_lower = data.family.to_ascii_lowercase();
    let hook = shared(context).borrow().font_hook.clone();
    let ok = hook.as_ref().is_none_or(|hook| hook(data));
    if ok {
        if css_face {
            with_face(&face.clone().into(), |f| f.bytes = Some(unpacked))?;
        }
        if hook.is_some() {
            shared(context).borrow_mut().fonts_changed();
            if css_face {
                reapply_loaded_css_faces(context, Some((face, &family_lower)));
            }
        }
    }
    let outcome = if ok {
        FontOutcome::Loaded
    } else {
        FontOutcome::Failed
    };
    settle(context, face, outcome)
}

/// What a face's descriptors say of the font: its family, and what text it is for.
fn font_data(descriptors: &[String], bytes: Arc<[u8]>) -> FontData {
    FontData {
        family: descriptors[0].trim().trim_matches(['"', '\'']).to_owned(),
        face: FaceDescriptors {
            weight: range_of(&descriptors[2], 400., |word| match word {
                "normal" => Some(400.),
                "bold" => Some(700.),
                number => number.parse().ok().filter(|n| (1. ..=1000.).contains(n)),
            }),
            slant: Slant::parse(&descriptors[1]),
            stretch: range_of(&descriptors[3], 100., stretch_percent),
            unicode_range: unicode_ranges(&descriptors[4]),
        },
        bytes,
    }
}

/// A descriptor's one value or two as a range in order (a page may write it reversed); `auto`,
/// or what does not read, is `default`.
fn range_of(text: &str, default: f32, value: impl Fn(&str) -> Option<f32>) -> [f32; 2] {
    let values: Option<Vec<f32>> = text
        .split_whitespace()
        .map(|word| value(&word.to_ascii_lowercase()))
        .collect();
    match values.as_deref() {
        Some([one]) => [*one, *one],
        Some([a, b]) => [a.min(*b), a.max(*b)],
        _ => [default, default],
    }
}

/// The bytes of a face the host was asked for arrived: see [`crate::Document::settle_font_bytes`].
pub fn deliver_face(context: &mut Context, id: FontFaceId, bytes: Arc<[u8]>) -> JsResult<()> {
    let face = shared(context).borrow_mut().fonts.pending.remove(&id);
    match face {
        Some(face) => accept(context, &face, bytes),
        None => Ok(()),
    }
}

/// The host fetched the face it was asked for: see [`crate::Document::settle_font`].
pub fn settle_face(context: &mut Context, id: FontFaceId, outcome: FontOutcome) -> JsResult<()> {
    let face = shared(context).borrow_mut().fonts.pending.remove(&id);
    match face {
        Some(face) => settle(context, &face, outcome),
        None => Ok(()),
    }
}

/// `face.load()`: a face with an address asks the host for it, one already loading or loaded
/// answers as it is.
fn load_face(context: &mut Context, face: &JsObject) -> JsResult<JsValue> {
    let value = face.clone().into();
    let (id, source, loaded, status) = with_face(&value, |f| {
        (f.id, f.source.clone(), f.loaded.to_js_value(), f.status)
    })?;
    if status == FaceStatus::Unloaded {
        with_face(&value, |f| f.status = FaceStatus::Loading)?;
        if let Source::Url(url) = &source {
            let state = shared(context);
            let mut state = state.borrow_mut();
            let url = state.base_url().join(url).map_or(url.clone(), String::from);
            state.fonts.pending.insert(id, face.clone());
            state.requests.push(Request::LoadFont { face: id, url });
        }
        refresh(context, false)?;
        if let Source::Nothing = source {
            settle(context, face, FontOutcome::Failed)?;
        }
    }
    Ok(loaded)
}

fn is_loading(faces: &[JsObject]) -> bool {
    let status = |face: &JsObject| with_face(&face.clone().into(), |f| f.status);
    faces
        .iter()
        .any(|face| status(face) == Ok(FaceStatus::Loading))
}

/// Brings the set's `status`, `ready` and events in line with its faces.
fn refresh(context: &mut Context, failed: bool) -> JsResult<()> {
    let faces = shared(context).borrow().fonts.faces.clone();
    let loading = is_loading(&faces);
    let was_loading = std::mem::replace(&mut shared(context).borrow_mut().fonts.loading, loading);
    if loading == was_loading && !failed {
        return Ok(());
    }
    if loading {
        let (promise, resolvers) = JsPromise::new_pending(context);
        let state = shared(context);
        let mut state = state.borrow_mut();
        if matches!(state.fonts.ready, Ready::Settled(_)) {
            state.fonts.ready = Ready::Pending {
                promise: promise.into(),
                resolve: resolvers.resolve.into(),
            };
        }
        drop(state);
        return announce(context, "loading");
    }
    if failed {
        announce(context, "loadingerror")?;
    }
    announce(context, "loadingdone")?;
    let set = font_set(context)?;
    // `ready` stays the promise it was, now fulfilled with the set.
    let ready = std::mem::take(&mut shared(context).borrow_mut().fonts.ready);
    let promise = match ready {
        Ready::Pending { promise, resolve } => {
            verve::call(context, &resolve, &JsValue::undefined(), &[set])?;
            promise
        }
        Ready::Settled(promise) => promise,
    };
    shared(context).borrow_mut().fonts.ready = Ready::Settled(promise);
    Ok(())
}

/// Fires the event `kind` at the set.
fn announce(context: &mut Context, kind: &str) -> JsResult<()> {
    let set = font_set(context)?;
    let bubbles = ("bubbles", false.into());
    super::events::fire(context, &set, "Event", kind, &[bubbles])?;
    Ok(())
}

/// The family names of a font shorthand, lower case.
fn families(font: &str) -> Vec<String> {
    let longhands = crate::css::font_longhands(font).unwrap_or_default();
    let family = longhands
        .into_iter()
        .find(|(name, _)| *name == "font-family");
    let family = family.map(|(_, family)| family).unwrap_or_default();
    if let Some(names) = crate::css::family_names(&family) {
        return names.iter().map(|name| name.to_ascii_lowercase()).collect();
    }
    let unquote = |family: &str| family.trim().trim_matches(['"', '\'']).to_ascii_lowercase();
    family.split(',').map(unquote).collect()
}

/// Every face in the set whose family `font` lists, with its status.
fn statuses(context: &Context, font: &str) -> JsResult<Vec<(JsObject, FaceStatus)>> {
    let wanted = families(font);
    let faces = shared(context).borrow().fonts.faces.clone();
    let mut found = Vec::new();
    for face in faces {
        let (family, status) = with_face(&face.clone().into(), |f| {
            let family = f.descriptors[0].trim_matches(['"', '\'']);
            (family.to_ascii_lowercase(), f.status)
        })?;
        if wanted.contains(&family) {
            found.push((face, status));
        }
    }
    Ok(found)
}

/// `document.fonts`.
pub fn font_set(context: &mut Context) -> JsResult<JsValue> {
    if let Some(set) = &shared(context).borrow().fonts.set {
        return Ok(set.clone().into());
    }
    let target = constructor_of(context, "EventTarget").expect("made");
    let set = target.construct(&[], None, context)?;
    let prototype = crate::state::class_prototype(context, "FontFaceSet");
    set.set_prototype_in(Some(prototype), context.heap_mut());
    let ready = native::settled(Ok(set.clone().into()), context)?;
    let state = shared(context);
    let mut state = state.borrow_mut();
    state.fonts.set = Some(set.clone());
    // Faces may be loading already (a sheet's, before any script asked for the set): `ready`
    // then waits for them.
    if let Ready::Settled(_) = state.fonts.ready {
        state.fonts.ready = Ready::Settled(ready);
    }
    Ok(set.into())
}

/// The `FontFace` a method of the set was given.
fn face_arg(args: &[JsValue], method: &str, context: &mut Context) -> JsResult<JsObject> {
    let class = constructor_of(context, "FontFace").expect("made");
    match arg(args, 0).as_object() {
        Some(face) if JsValue::from(face.clone()).instance_of(&class.into(), context)? => Ok(face),
        _ => Err(type_error(format!(
            "Failed to execute '{method}' on 'FontFaceSet': parameter 1 is not of type 'FontFace'."
        ))),
    }
}

fn faces_iterator(context: &mut Context) -> JsResult<JsValue> {
    read_css_faces(context)?;
    let faces = shared(context).borrow().fonts.faces.clone();
    let faces = native::array(context, faces.into_iter().map(JsValue::from).collect());
    call_method(&faces, "values", &[], context)
}

const SET_METHODS: &[Method] = &[
    ("add", 1, |this, args, cx| {
        let face = face_arg(args, "add", cx)?;
        read_css_faces(cx)?;
        if shared(cx).borrow().fonts.faces.contains(&face) {
            return Ok(this.clone());
        }
        if is_css(&face) {
            return Err(dom_error(
                cx,
                "Failed to execute 'add' on 'FontFaceSet': A FontFace a @font-face rule made cannot be added again.",
                "InvalidModificationError",
            ));
        }
        shared(cx).borrow_mut().fonts.faces.push(face);
        refresh(cx, false)?;
        Ok(this.clone())
    }),
    ("delete", 1, |_, args, cx| {
        let face = face_arg(args, "delete", cx)?;
        // A rule's face leaves the set with its rule only.
        if is_css(&face) {
            return Ok(false.into());
        }
        let removed = {
            let state = shared(cx);
            let faces = &mut state.borrow_mut().fonts.faces;
            let before = faces.len();
            faces.retain(|f| *f != face);
            faces.len() != before
        };
        refresh(cx, false)?;
        Ok(removed.into())
    }),
    ("has", 1, |_, args, cx| {
        let face = face_arg(args, "has", cx)?;
        read_css_faces(cx)?;
        Ok(shared(cx).borrow().fonts.faces.contains(&face).into())
    }),
    ("clear", 0, |_, _, cx| {
        read_css_faces(cx)?;
        shared(cx).borrow_mut().fonts.faces.retain(is_css);
        refresh(cx, false)?;
        Ok(JsValue::undefined())
    }),
    ("forEach", 1, |this, args, cx| {
        read_css_faces(cx)?;
        let faces = shared(cx).borrow().fonts.faces.clone();
        for face in faces {
            let face: JsValue = face.into();
            let given = [face.clone(), face, this.clone()];
            verve::call(cx, &arg(args, 0), &arg(args, 1), &given)?;
        }
        Ok(JsValue::undefined())
    }),
    ("values", 0, |_, _, cx| faces_iterator(cx)),
    ("keys", 0, |_, _, cx| faces_iterator(cx)),
    ("check", 1, |_, args, cx| {
        let font = text_of(&arg(args, 0), cx)?;
        read_css_faces(cx)?;
        let loaded = statuses(cx, &font)?
            .iter()
            .all(|(_, status)| *status == FaceStatus::Loaded);
        Ok(loaded.into())
    }),
    ("load", 1, |_, args, cx| {
        let font = text_of(&arg(args, 0), cx)?;
        read_css_faces(cx)?;
        let mut loads = Vec::new();
        for (face, _) in statuses(cx, &font)? {
            loads.push(load_face(cx, &face)?);
        }
        let promise = cx.global_object().get(js_string!("Promise"), cx)?;
        let loads = native::array(cx, loads);
        call_method(&promise, "all", &[loads], cx)
    }),
];

const SET_ACCESSORS: &[Accessor] = &[
    (
        "size",
        Some(|_, _, cx| {
            read_css_faces(cx)?;
            Ok(shared(cx).borrow().fonts.faces.len().into())
        }),
        None,
    ),
    (
        "status",
        Some(|_, _, cx| {
            read_css_faces(cx)?;
            let loading = shared(cx).borrow().fonts.loading;
            Ok(js_text(if loading { "loading" } else { "loaded" }))
        }),
        None,
    ),
    (
        "ready",
        Some(|_, _, cx| {
            read_css_faces(cx)?;
            Ok(match &shared(cx).borrow().fonts.ready {
                Ready::Settled(promise) | Ready::Pending { promise, .. } => promise.clone(),
            })
        }),
        None,
    ),
];

/// The descriptor `AT` of `DESCRIPTORS`, read.
fn descriptor<const AT: usize>(
    this: &JsValue,
    _: &[JsValue],
    _: &mut Context,
) -> JsResult<JsValue> {
    with_face(this, |f| js_text(&f.descriptors[AT]))
}

/// The descriptor `AT` of `DESCRIPTORS`, written.
fn set_descriptor<const AT: usize>(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let value = text_of(&arg(args, 0), context)?;
    with_face(this, |f| f.descriptors[AT] = value)?;
    Ok(JsValue::undefined())
}

macro_rules! descriptor_accessors {
    ($($at:literal $name:literal),*) => {
        &[$(($name, Some(descriptor::<$at>), Some(set_descriptor::<$at>))),*]
    };
}

const FACE_ACCESSORS: &[Accessor] = descriptor_accessors!(
    0 "family", 1 "style", 2 "weight", 3 "stretch", 4 "unicodeRange", 5 "variant",
    6 "featureSettings", 7 "variationSettings", 8 "display", 9 "ascentOverride",
    10 "descentOverride", 11 "lineGapOverride", 12 "sizeAdjust"
);

/// What a script reads of a face and cannot write.
const FACE_STATE: &[Accessor] = &[
    (
        "status",
        Some(|this, _, _| with_face(this, |f| js_text(f.status.as_str()))),
        None,
    ),
    (
        "loaded",
        Some(|this, _, _| with_face(this, |f| f.loaded.to_js_value())),
        None,
    ),
];

const FACE_METHODS: &[Method] = &[("load", 0, |this, _, cx| {
    let face = this
        .as_object()
        .ok_or_else(|| type_error("Illegal invocation"))?;
    load_face(cx, &face)
})];

/// Makes `FontFace` and `FontFaceSet`, whose one instance is `document.fonts`.
pub fn install(context: &mut Context) -> JsResult<()> {
    let (_, face) = webidl_class(
        context,
        WebIdlClass {
            name: "FontFace",
            length: 2,
            construct: construct_face,
            parent: None,
            methods: FACE_METHODS,
            accessors: FACE_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    super::extend_prototype(context, &face, &[], FACE_STATE)?;
    let (_, set) = webidl_class(
        context,
        WebIdlClass {
            name: "FontFaceSet",
            length: 0,
            construct: illegal_constructor,
            parent: Some("EventTarget"),
            methods: SET_METHODS,
            accessors: SET_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    let iterate = function(context, "values", 0, |_, _, cx| faces_iterator(cx));
    hidden(&set, JsSymbol::iterator(), iterate, context)?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::families;

    #[test]
    fn a_quoted_family_is_read_as_a_css_string() {
        assert_eq!(
            families(r#"12px "Noto, Sans", serif"#),
            ["noto, sans", "serif"]
        );
        assert_eq!(families(r#"12px "\41 BC""#), ["abc"]);
        assert_eq!(families(r#"12px " Foo ""#), [" foo "]);
    }

    #[test]
    fn a_list_that_is_not_well_formed_is_read_as_it_was() {
        assert_eq!(families(r#"12px "Foo, Bar"#), ["foo", "bar"]);
        assert_eq!(families("12px a,,b"), ["a", "", "b"]);
        assert_eq!(families(r#"12px Foo "x""#), ["foo \"x"]);
        assert_eq!(families(r"12px a\,b"), ["a\\", "b"]);
        assert_eq!(families(r#"12px ""Foo"""#), ["foo"]);
        assert_eq!(families(r#"12px "" a"#), [" a"]);
        assert_eq!(families("12px \"Foo\\\n\""), ["foo\\\n"]);
        assert_eq!(families("12px"), [""]);
    }
}

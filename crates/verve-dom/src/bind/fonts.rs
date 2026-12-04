//! `document.fonts` (`FontFaceSet`) and `FontFace`: the fonts a page adds, their loading state
//! (`unloaded`, `loading`, `loaded`, `error`), `check()` and `load()` by font shorthand, and the
//! `loading`, `loadingdone` and `loadingerror` events.
//!
//! A face lives in Rust (its descriptors, status and the promise `loaded` settles); the object
//! a script holds only reads and writes it. Bytes given to `new FontFace(family, buffer)` are
//! loaded at once. A face given an address asks the host to fetch it when `load()` is called
//! ([`crate::Request::LoadFont`]) and waits in `loading` until the host answers with
//! [`crate::Document::settle_font`].

use std::collections::HashMap;
use std::sync::Arc;

use boa_engine::{
    Context, Finalize, JsData, JsObject, JsResult, JsSymbol, JsValue, Trace,
    heap::{HeapObj, HeapRefCell, HeapVal},
    js_string,
    object::builtins::JsPromise,
};
use verve::native::{
    self, arg, function, get, hidden, illegal_constructor, js_text, text_of, type_error,
};

use super::{
    Accessor, Method, WebIdlClass, call_method, constructor_of, dom_error, prototype_of_target,
    webidl_class,
};
use crate::state::shared;
use crate::{FontData, FontFaceId, FontOutcome, Request};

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

#[derive(Trace, Finalize)]
struct Face {
    #[unsafe_ignore_trace]
    id: FontFaceId,
    #[unsafe_ignore_trace]
    descriptors: Vec<String>,
    #[unsafe_ignore_trace]
    status: FaceStatus,
    #[unsafe_ignore_trace]
    source: Source,
    /// The promise of `loaded`, and what settles it.
    loaded: HeapVal,
    resolve: HeapObj,
    reject: HeapObj,
}

#[derive(Trace, Finalize, JsData)]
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
}

/// Runs `f` on the face `value` is the object of.
fn with_face<R>(value: &JsValue, f: impl FnOnce(&mut Face) -> R) -> JsResult<R> {
    let object = value.as_object();
    match object.as_ref().and_then(|o| o.downcast_ref::<FaceData>()) {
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
    let (promise, resolvers) = JsPromise::new_pending(context);
    let id = FontFaceId(shared(context).borrow_mut().id());
    let prototype = prototype_of_target(new_target, context)?;
    let bytes = match source {
        Source::Bytes => verve::encoding::bytes_of(&arg(args, 1), context)?.unwrap_or_default(),
        Source::Url(_) => Vec::new(),
    };
    let has_bytes = matches!(source, Source::Bytes);
    let face = Face {
        id,
        descriptors,
        status: FaceStatus::Unloaded,
        source,
        loaded: HeapVal::from_js_value(promise.into()),
        resolve: HeapObj::from_js_object(resolvers.resolve.into()),
        reject: HeapObj::from_js_object(resolvers.reject.into()),
    };
    let object = JsObject::from_proto_and_data_in(
        prototype,
        FaceData(HeapRefCell::new(face)),
        context.heap_mut(),
    );
    if has_bytes {
        accept(context, &object, bytes.into())?;
    }
    Ok(object.into())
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

/// A face's bytes are in: the page's text takes them if it can (see
/// [`crate::Document::set_font_provider`]), and the face loads or fails by its answer. The layout
/// is stale after a font it uses.
fn accept(context: &mut Context, face: &JsObject, bytes: Arc<[u8]>) -> JsResult<()> {
    let data = with_face(&face.clone().into(), |f| font_data(&f.descriptors, bytes))?;
    let hook = shared(context).borrow().font_hook.clone();
    let ok = hook.as_ref().is_none_or(|hook| hook(data));
    if ok && hook.is_some() {
        shared(context).borrow_mut().laid = None;
    }
    let outcome = if ok {
        FontOutcome::Loaded
    } else {
        FontOutcome::Failed
    };
    settle(context, face, outcome)
}

/// What a face's descriptors say of the font: its family, the lower end of its weight and its
/// slant.
fn font_data(descriptors: &[String], bytes: Arc<[u8]>) -> FontData {
    let weight = match descriptors[2].split_whitespace().next() {
        Some("bold") => 700.,
        Some(word) => word.parse().unwrap_or(400.),
        None => 400.,
    };
    FontData {
        family: descriptors[0].trim().trim_matches(['"', '\'']).to_owned(),
        weight,
        italic: descriptors[1].starts_with("italic") || descriptors[1].starts_with("oblique"),
        bytes,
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
        if let Source::Url(url) = source {
            let state = shared(context);
            let mut state = state.borrow_mut();
            let url = state.base_url().join(&url).map_or(url, String::from);
            state.fonts.pending.insert(id, face.clone());
            state.requests.push(Request::LoadFont { face: id, url });
        }
        refresh(context, false)?;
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
    let ready = std::mem::replace(
        &mut shared(context).borrow_mut().fonts.ready,
        Ready::Settled(set.clone()),
    );
    if let Ready::Pending { resolve, .. } = ready {
        verve::call(context, &resolve, &JsValue::undefined(), &[set])?;
    }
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
    state.fonts.ready = Ready::Settled(ready);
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
    let faces = shared(context).borrow().fonts.faces.clone();
    let faces = native::array(context, faces.into_iter().map(JsValue::from).collect());
    call_method(&faces, "values", &[], context)
}

const SET_METHODS: &[Method] = &[
    ("add", 1, |this, args, cx| {
        let face = face_arg(args, "add", cx)?;
        {
            let state = shared(cx);
            let faces = &mut state.borrow_mut().fonts.faces;
            if !faces.contains(&face) {
                faces.push(face);
            }
        }
        refresh(cx, false)?;
        Ok(this.clone())
    }),
    ("delete", 1, |_, args, cx| {
        let face = face_arg(args, "delete", cx)?;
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
        Ok(shared(cx).borrow().fonts.faces.contains(&face).into())
    }),
    ("clear", 0, |_, _, cx| {
        shared(cx).borrow_mut().fonts.faces.clear();
        refresh(cx, false)?;
        Ok(JsValue::undefined())
    }),
    ("forEach", 1, |this, args, cx| {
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
        let loaded = statuses(cx, &font)?
            .iter()
            .all(|(_, status)| *status == FaceStatus::Loaded);
        Ok(loaded.into())
    }),
    ("load", 1, |_, args, cx| {
        let font = text_of(&arg(args, 0), cx)?;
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
        Some(|_, _, cx| Ok(shared(cx).borrow().fonts.faces.len().into())),
        None,
    ),
    (
        "status",
        Some(|_, _, cx| {
            let loading = shared(cx).borrow().fonts.loading;
            Ok(js_text(if loading { "loading" } else { "loaded" }))
        }),
        None,
    ),
    (
        "ready",
        Some(|_, _, cx| {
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

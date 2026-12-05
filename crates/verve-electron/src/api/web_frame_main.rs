//! `WebFrameMain`: a page's main frame, which can be sent messages and has an `ipc` of its own, a
//! URL and a name, and runs scripts; and each of the page's other frames ([`sub_frames`]), which
//! has its URL, origin and name, its place in the page's tree of frames, and runs scripts in its
//! own realm. A frame's document has no `ipcRenderer`, so what is sent to a frame other than the
//! main one is dropped.

use boa_engine::native_function::NativeFunctionPointer;
use boa_engine::{Context, JsObject, JsResult, JsValue};
use verve::native::{self, ClassSpec, NewOnly};

use std::rc::Rc;

use verve::native::{arg, js_text};

use super::define::{self, Args, Kind};
use super::sub_frames::{self, SUB_FRAME, SubFrame};
use super::windows::WindowRecord;
use super::{contents_ipc, shared};
use crate::ids::ContentsId;
use crate::ipc::{self, MAIN_FRAME};

/// The kind of object a page's main frame is, in [`define`]'s table.
pub(crate) const FRAME: Kind = Kind("WebFrameMain");

/// The frame a `WebFrameMain` stands for, while it is there.
enum Frame {
    /// A page's main frame, with its window.
    Main(ContentsId, Rc<WindowRecord>),
    /// One of a page's other frames, by its routing id.
    Sub(u32, SubFrame),
}

impl Frame {
    fn contents(&self) -> ContentsId {
        match self {
            Frame::Main(id, _) => *id,
            Frame::Sub(_, frame) => frame.contents,
        }
    }

    /// Its routing id, which is also its `frameTreeNodeId`.
    fn routing(&self) -> u32 {
        match self {
            Frame::Main(..) => MAIN_FRAME,
            Frame::Sub(routing, _) => *routing,
        }
    }

    /// The frames in it, as `frames` lists them.
    fn inner(&self) -> Option<u32> {
        match self {
            Frame::Main(..) => None,
            Frame::Sub(routing, _) => Some(*routing),
        }
    }
}

/// The frame `this` stands for: `Object has been destroyed` for a main frame whose page is gone,
/// Electron's "disposed" error for another frame that is gone.
fn frame_of(this: &JsValue, context: &mut Context) -> JsResult<Frame> {
    if let Some(found) = sub_frames::of(this, context) {
        let (routing, frame) = found?;
        return Ok(Frame::Sub(routing, frame));
    }
    let (id, record) = live_frame(this, context)?;
    Ok(Frame::Main(id, record))
}

const METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("executeJavaScript", 1, |this, args, cx| {
        let frame = frame_of(this, cx)?;
        let code = native::text_of(&arg(args, 0), cx)?;
        let gesture = arg(args, 1).to_boolean();
        let calls = &shared(cx).calls;
        match frame {
            Frame::Main(id, _) => calls.execute(cx, id, (code, 0, gesture)),
            Frame::Sub(_, frame) => {
                calls.execute_in_frame(cx, (frame.contents, frame.number), (code, gesture))
            }
        }
    }),
    ("reload", 0, |this, _, cx| {
        match frame_of(this, cx)? {
            Frame::Main(_, record) => super::navigation::reload(cx, &record)?,
            Frame::Sub(_, frame) => {
                let reload = ("location.reload()".to_owned(), false);
                let calls = &shared(cx).calls;
                calls.execute_in_frame(cx, (frame.contents, frame.number), reload)?;
            }
        }
        Ok(JsValue::undefined())
    }),
    ("collectJavaScriptCallStack", 0, |this, _, cx| {
        frame_of(this, cx)?;
        define::rejected(cx, "webFrameMain.collectJavaScriptCallStack")
    }),
    ("isDestroyed", 0, |this, _, cx| {
        let gone = frame_of(this, cx).is_err();
        Ok(gone.into())
    }),
    ("send", 1, |this, args, cx| {
        // A frame whose page is gone takes a message and drops it.
        if let Some(id) = open_frame(this, cx) {
            contents_ipc::send(cx, id, args)?;
        }
        Ok(JsValue::undefined())
    }),
    ("postMessage", 2, |this, args, cx| {
        if let Some(id) = open_frame(this, cx) {
            contents_ipc::post(cx, id, args)?;
        }
        Ok(JsValue::undefined())
    }),
];

const ACCESSORS: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)] = &[
    (
        "url",
        |this, _, cx| match frame_of(this, cx)? {
            Frame::Main(_, record) => Ok(js_text(&record.page_state.url.borrow())),
            Frame::Sub(_, frame) => Ok(js_text(&frame.url)),
        },
        None,
    ),
    (
        "origin",
        |this, _, cx| match frame_of(this, cx)? {
            Frame::Main(_, record) => Ok(js_text(&frame_origin(&record.page_state.url.borrow()))),
            Frame::Sub(_, frame) => Ok(js_text(&frame.origin)),
        },
        None,
    ),
    (
        "name",
        |this, _, cx| match frame_of(this, cx)? {
            Frame::Main(..) => Ok(js_text("")),
            Frame::Sub(_, frame) => Ok(js_text(&frame.name)),
        },
        None,
    ),
    (
        "top",
        |this, _, cx| match frame_of(this, cx)? {
            Frame::Main(..) => Ok(this.clone()),
            Frame::Sub(_, frame) => Ok(main_frame(cx, frame.contents)),
        },
        None,
    ),
    ("parent", parent_of, None),
    (
        "frames",
        |this, _, cx| {
            let frame = frame_of(this, cx)?;
            let inner = sub_frames::children(cx, frame.contents(), frame.inner());
            let inner = inner.into_iter().map(Into::into).collect();
            Ok(native::array(cx, inner))
        },
        None,
    ),
    (
        "framesInSubtree",
        |this, _, cx| {
            let frame = frame_of(this, cx)?;
            let inner = sub_frames::subtree(cx, frame.contents(), frame.inner());
            let all = std::iter::once(this.clone()).chain(inner.into_iter().map(Into::into));
            Ok(native::array(cx, all.collect()))
        },
        None,
    ),
    (
        "frameToken",
        |this, _, cx| {
            let frame = frame_of(this, cx)?;
            Ok(js_text(&frame_token(frame.contents(), frame.routing())))
        },
        None,
    ),
    (
        "visibilityState",
        |this, _, cx| {
            frame_of(this, cx)?;
            Ok(js_text("visible"))
        },
        None,
    ),
    (
        "detached",
        |this, _, cx| match sub_frames::of(this, cx) {
            // A frame other than the main one that is gone says so rather than throw.
            Some(found) => Ok(found.is_err().into()),
            None => {
                frame_of(this, cx)?;
                Ok(false.into())
            }
        },
        None,
    ),
    (
        "processId",
        |this, _, cx| {
            let frame = frame_of(this, cx)?;
            Ok(ipc::process_id(frame.contents()).into())
        },
        None,
    ),
    (
        "routingId",
        |this, _, cx| Ok(frame_of(this, cx)?.routing().into()),
        None,
    ),
    (
        "frameTreeNodeId",
        |this, _, cx| Ok(frame_of(this, cx)?.routing().into()),
        None,
    ),
    ("ipc", ipc_of, None),
];

/// `parent`: `null` for a main frame, the frame another frame is in.
fn parent_of(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    match frame_of(this, context)? {
        Frame::Main(..) => Ok(JsValue::null()),
        Frame::Sub(_, frame) => match frame.parent {
            Some(parent) => Ok(sub_frames::live(context, parent)
                .map_or_else(JsValue::null, |parent| parent.object.into())),
            None => Ok(main_frame(context, frame.contents)),
        },
    }
}

/// The `WebFrameMain` class, which a script never constructs.
pub(crate) fn make_class(context: &mut Context) -> JsResult<JsObject> {
    let (class, _) = native::class(
        context,
        ClassSpec {
            name: "WebFrameMain",
            methods: METHODS,
            accessors: ACCESSORS,
            new_only: Some(NewOnly::Native),
            ..ClassSpec::default()
        },
    )?;
    Ok(class)
}

/// The main frame object of page `id`.
pub(crate) fn make(context: &mut Context, id: ContentsId) -> JsResult<JsObject> {
    let class = super::ipc_main::state(context)?.frame_class.clone();
    let frame = class.construct(&[], None, context)?;
    define::bind(&frame, FRAME, id, context);
    Ok(frame)
}

/// The object of the frame of routing id `routing`, one of a page's other frames.
pub(crate) fn make_sub(context: &mut Context, routing: u32) -> JsResult<JsObject> {
    let class = super::ipc_main::state(context)?.frame_class.clone();
    let frame = class.construct(&[], None, context)?;
    define::bind(&frame, SUB_FRAME, routing, context);
    Ok(frame)
}

/// The main frame of page `contents`, `null` once it is gone.
fn main_frame(context: &mut Context, contents: ContentsId) -> JsValue {
    contents_ipc::page(context, contents)
        .ok()
        .flatten()
        .map_or_else(JsValue::null, |page| page.frame.into())
}

/// The page `this` main frame belongs to, while it has its window.
fn open_frame(this: &JsValue, context: &mut Context) -> Option<ContentsId> {
    let id = define::id_of(this, FRAME, context)?;
    contents_ipc::is_open(context, id).then_some(id)
}

/// `webFrameMain.ipc`.
fn ipc_of(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    match frame_of(this, context)? {
        Frame::Main(id, _) => match contents_ipc::page(context, id)? {
            Some(page) => Ok(page.frame_ipc.into()),
            None => Err(define::destroyed()),
        },
        Frame::Sub(_, frame) => Ok(frame.ipc.into()),
    }
}

/// The page a main frame belongs to and its window, while a script can use them.
fn live_frame(this: &JsValue, context: &mut Context) -> JsResult<(ContentsId, Rc<WindowRecord>)> {
    let state = shared(context);
    define::live(this, FRAME, context, |id| state.showing(id))
}

/// The page whose main frame `frame` is.
pub(crate) fn contents_of(frame: &JsValue, context: &mut Context) -> Option<ContentsId> {
    define::id_of(frame, FRAME, context)
}

/// What `frameToken` says of the frame of routing id `routing` of page `id`.
fn frame_token(id: ContentsId, routing: u32) -> String {
    if routing == MAIN_FRAME {
        format!("frame-token-{id}")
    } else {
        format!("frame-token-{id}-{routing}")
    }
}

/// The origin of an address as `frame.origin` shows it: `file://` for a file, `null` for the opaque
/// (`data:`).
fn frame_origin(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(url) if url.scheme() == "file" => "file://".to_owned(),
        Ok(url) => url.origin().ascii_serialization(),
        Err(_) => "null".to_owned(),
    }
}

/// `require('electron').webFrameMain`: the frames found by their ids.
pub(crate) fn make_module(context: &mut Context) -> JsResult<JsValue> {
    let module = native::object(context);
    native::exports(
        context,
        &module,
        &[
            ("fromId", 2, |_, args, cx| {
                let [process, routing] = Args::new(args).numbers::<2>(cx)?;
                let Some(main) = frame_by_process(cx, process) else {
                    return Ok(JsValue::undefined());
                };
                if routing == f64::from(MAIN_FRAME) {
                    return Ok(main.into());
                }
                let contents = contents_of(&main.into(), cx);
                let found = contents
                    .zip(number(routing))
                    .and_then(|(contents, routing)| sub_frames::by_routing(cx, contents, routing));
                Ok(found.map_or(JsValue::undefined(), Into::into))
            }),
            ("fromFrameToken", 2, |_, args, cx| {
                let process = Args::new(args).f64(0, "processId", cx)?;
                let token = Args::new(&[arg(args, 1)]).string(0, "frameToken", cx)?;
                let Some(main) = frame_by_process(cx, process) else {
                    return Ok(JsValue::undefined());
                };
                let Some(contents) = contents_of(&main.clone().into(), cx) else {
                    return Ok(JsValue::undefined());
                };
                if token == frame_token(contents, MAIN_FRAME) {
                    return Ok(main.into());
                }
                let routing = token
                    .strip_prefix(&format!("frame-token-{contents}-"))
                    .and_then(|routing| routing.parse::<u32>().ok());
                let found =
                    routing.and_then(|routing| sub_frames::by_routing(cx, contents, routing));
                Ok(found.map_or(JsValue::undefined(), Into::into))
            }),
        ],
    )?;
    Ok(module.into())
}

/// `routing` as a routing id, when it is one.
fn number(routing: f64) -> Option<u32> {
    (routing.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&routing))
        .then_some(routing as u32)
}

/// The main frame of the page whose process id is `process`.
fn frame_by_process(context: &mut Context, process: f64) -> Option<JsObject> {
    let windows = shared(context).windows.newest_first();
    let record = windows
        .iter()
        .find(|w| f64::from(ipc::process_id(w.page.contents)) == process)?;
    contents_ipc::page(context, record.page.contents)
        .ok()
        .flatten()
        .map(|page| page.frame)
}

//! The frames of a page other than its main frame, as `webFrameMain` shows them (`docs/frames.md`,
//! step 7). The page tells of each one as it is made, sent somewhere, loaded, refused and gone
//! ([`FrameEvent`]); each is one `WebFrameMain`, numbered for the app (its `routingId` and
//! `frameTreeNodeId`), until it is gone, after which it says it was disposed, as Electron's does.
//! What Electron does was seen in Electron 39.8.10 (`E:/verve-test/frames-probe`): `frames` are a
//! frame's own, `framesInSubtree` the frame and all in it level by level, a refused frame keeps the
//! address it was sent to with the origin `null`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use boa_engine::{Context, JsError, JsNativeError, JsObject, JsResult, JsValue};
use verve::native::js_text;
use verve_dom::FrameEvent;

use super::page_events::error_name;
use super::{contents_ipc, define, ipc_main};
use crate::ids::ContentsId;
use crate::ipc::{self, MAIN_FRAME};

/// The kind of object a frame other than a page's main frame is, in [`define`]'s table.
pub(crate) const SUB_FRAME: define::Kind = define::Kind("WebFrameMain (subframe)");

/// What Electron throws when a frame that is gone is asked anything.
const DISPOSED: &str = "Render frame was disposed before WebFrameMain could be accessed";

/// One frame of a page, not its main frame.
#[derive(Clone)]
pub(crate) struct SubFrame {
    pub(crate) contents: ContentsId,
    /// The page's number for it ([`FrameEvent`]).
    pub(crate) number: u32,
    /// The routing id of the frame it is in; `None` for the page's main frame.
    pub(crate) parent: Option<u32>,
    pub(crate) object: JsObject,
    /// Its `ipc`, which hears nothing: a frame's document has no `ipcRenderer`.
    pub(crate) ipc: JsObject,
    pub(crate) url: String,
    pub(crate) origin: String,
    pub(crate) name: String,
}

/// The frames of every page, by routing id.
#[derive(Default)]
struct SubFrames {
    frames: RefCell<BTreeMap<u32, SubFrame>>,
    /// The last routing id given: the main frames have [`MAIN_FRAME`], the rest come after it.
    last: Cell<u32>,
}

fn registry(context: &mut Context) -> Rc<SubFrames> {
    if let Some(frames) = context.get_data::<Rc<SubFrames>>() {
        return Rc::clone(frames);
    }
    let made = Rc::new(SubFrames {
        frames: RefCell::default(),
        last: Cell::new(MAIN_FRAME),
    });
    context.insert_data(Rc::clone(&made));
    made
}

/// The error a frame that is gone throws.
pub(crate) fn disposed() -> JsError {
    JsNativeError::error().with_message(DISPOSED).into()
}

/// The frame of routing id `routing`, while it is there.
pub(crate) fn live(context: &mut Context, routing: u32) -> Option<SubFrame> {
    let frames = registry(context);
    let found = frames.frames.borrow().get(&routing).cloned();
    found.filter(|frame| contents_ipc::is_open(context, frame.contents))
}

/// The routing id of the frame `this` stands for, and the frame, while it is there.
pub(crate) fn of(this: &JsValue, context: &mut Context) -> Option<JsResult<(u32, SubFrame)>> {
    let routing = define::id_of(this, SUB_FRAME, context)?;
    Some(
        live(context, routing)
            .map(|frame| (routing, frame))
            .ok_or_else(disposed),
    )
}

/// The frames of page `contents` in the frame `parent` (`None`: the main frame), in the order they
/// were made.
pub(crate) fn children(
    context: &mut Context,
    contents: ContentsId,
    parent: Option<u32>,
) -> Vec<JsObject> {
    let frames = registry(context);
    let frames = frames.frames.borrow();
    frames
        .values()
        .filter(|frame| frame.contents == contents && frame.parent == parent)
        .map(|frame| frame.object.clone())
        .collect()
}

/// The frames in the frame `parent` of page `contents` (`None`: the main frame), and those in them,
/// level by level.
pub(crate) fn subtree(
    context: &mut Context,
    contents: ContentsId,
    parent: Option<u32>,
) -> Vec<JsObject> {
    let frames = registry(context);
    let frames = frames.frames.borrow();
    let mut found = Vec::new();
    let mut level = vec![parent];
    while !level.is_empty() {
        let mut next = Vec::new();
        for (routing, frame) in frames.iter() {
            if frame.contents == contents && level.contains(&frame.parent) {
                found.push(frame.object.clone());
                next.push(Some(*routing));
            }
        }
        level = next;
    }
    found
}

/// The frame of page `contents` that `routing` names, as `webFrameMain.fromId` finds it.
pub(crate) fn by_routing(
    context: &mut Context,
    contents: ContentsId,
    routing: u32,
) -> Option<JsObject> {
    live(context, routing)
        .filter(|frame| frame.contents == contents)
        .map(|frame| frame.object)
}

/// What page `contents` said of one of its frames: the frame's `WebFrameMain` is made, brought up to
/// date or let go of, and the page's `webContents` emits what Electron emits for it.
pub(crate) fn frame_event(context: &mut Context, contents: ContentsId, event: FrameEvent) {
    let Ok(page) = contents_ipc::contents_object(context, contents) else {
        return;
    };
    let frames = registry(context);
    let heard = Heard {
        frames: &frames,
        page: &page,
        contents,
    };
    match event {
        FrameEvent::Created {
            frame,
            parent,
            name,
        } => heard.created(context, frame, parent, name),
        FrameEvent::Navigated {
            frame,
            url,
            origin,
            status,
            name,
        } => {
            let Some(routing) = heard.update(frame, |known| {
                known.url.clone_from(&url);
                known.origin = origin;
                known.name = name;
            }) else {
                return;
            };
            let said = [
                js_text(&url),
                status.into(),
                js_text(verve::status_text(status)),
            ];
            heard.say(context, "did-frame-navigate", &said, routing);
        }
        FrameEvent::Loaded { frame } => {
            if let Some(routing) = heard.routing_of(frame) {
                heard.say(context, "did-frame-finish-load", &[], routing);
            }
        }
        FrameEvent::Failed {
            frame,
            code,
            description,
            url,
        } => {
            let Some(routing) = heard.update(frame, |known| {
                known.url.clone_from(&url);
                known.origin = "null".to_owned();
            }) else {
                return;
            };
            let name = error_name(&description);
            let said = [code.into(), js_text(name), js_text(&url)];
            for name in ["did-fail-provisional-load", "did-fail-load"] {
                heard.say(context, name, &said, routing);
            }
        }
        FrameEvent::Gone { frame } => {
            if let Some(routing) = heard.routing_of(frame) {
                frames.frames.borrow_mut().remove(&routing);
            }
        }
    }
}

/// A page's word about one of its frames, as it is dealt with.
struct Heard<'a> {
    frames: &'a SubFrames,
    /// The page's `webContents`.
    page: &'a JsObject,
    contents: ContentsId,
}

impl Heard<'_> {
    /// The routing id of the page's frame numbered `number`.
    fn routing_of(&self, number: u32) -> Option<u32> {
        let frames = self.frames.frames.borrow();
        frames
            .iter()
            .find(|(_, frame)| frame.contents == self.contents && frame.number == number)
            .map(|(routing, _)| *routing)
    }

    /// Changes what is known of the page's frame numbered `number`; its routing id.
    fn update(&self, number: u32, change: impl FnOnce(&mut SubFrame)) -> Option<u32> {
        let routing = self.routing_of(number)?;
        if let Some(known) = self.frames.frames.borrow_mut().get_mut(&routing) {
            change(known);
        }
        Some(routing)
    }

    /// Emits `name` with `said` and the frame's `(isMainFrame, processId, routingId)`.
    fn say(&self, context: &mut Context, name: &str, said: &[JsValue], routing: u32) {
        let tail = [
            false.into(),
            ipc::process_id(self.contents).into(),
            routing.into(),
        ];
        let args = [said, &tail].concat();
        define::emit_reporting(context, self.page, name, &args);
    }

    /// The page made the frame numbered `number`, in the frame numbered `parent` (`None`: its main
    /// frame): its `WebFrameMain` is made, and `frame-created` says so.
    fn created(&self, context: &mut Context, number: u32, parent: Option<u32>, name: String) {
        let parent = match parent {
            Some(parent) => match self.routing_of(parent) {
                Some(routing) => Some(routing),
                None => return,
            },
            None => None,
        };
        let routing = self.frames.last.get() + 1;
        self.frames.last.set(routing);
        let made = super::web_frame_main::make_sub(context, routing)
            .and_then(|object| Ok((object, ipc_main::new_ipc(context)?)));
        let Ok((object, ipc)) = made else {
            return;
        };
        let frame = SubFrame {
            contents: self.contents,
            number,
            parent,
            object: object.clone(),
            ipc,
            url: String::new(),
            origin: "null".to_owned(),
            name,
        };
        self.frames.frames.borrow_mut().insert(routing, frame);
        if let Ok(details) = define::record(context, &[("frame", object.into())]) {
            define::emit_reporting(context, self.page, "frame-created", &[details.into()]);
        }
    }
}

/// Page `contents` shows another document, or is gone: its frames are gone.
pub(crate) fn forget_page(context: &mut Context, contents: ContentsId) {
    let frames = registry(context);
    frames
        .frames
        .borrow_mut()
        .retain(|_, frame| frame.contents != contents);
}

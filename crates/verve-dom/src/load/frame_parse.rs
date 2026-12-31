//! A frame's own parser (`docs/frames.md`, step 3). The document a frame is given (its
//! `srcdoc`, a `blob:`, what the loader brought) is read by a parser of its own, which stops at
//! each script as the window's parser does: the script runs in the frame's realm, one with a
//! `src` holds the parse until it has come and run, and what a script `document.write`s goes in
//! where the parser stands. The frame's document then goes through phases of its own:
//! `interactive`, `DOMContentLoaded` once its deferred scripts ran, and `complete`, with `load` at
//! its window and then at its `<iframe>`, once its scripts, what its elements asked for and its
//! own frames are in. The window's `load` waits for its frames'.

use std::collections::VecDeque;

use boa_engine::{Context, JsValue};
use encoding_rs::Encoding;
use url::Url;

use super::{Document, Flow, Phase, Ready, script};
use crate::bind::events;
use crate::bind::node::with_dom;
use crate::dom::NodeId;
use crate::html::{Step, StreamParser};
use crate::state::{State, shared};

/// A frame's document being read, and how far its load has gone.
pub(crate) struct FrameParse {
    /// The `<iframe>` it is read for.
    iframe: NodeId,
    /// What reads it, until it is read to its end.
    pub(crate) parser: Option<StreamParser>,
    /// Scripts parsed from an XML frame document, yielded in document order like `StreamParser`.
    pending_scripts: VecDeque<NodeId>,
    /// A script the parser stopped at that is not dealt with yet.
    stopped_at: Option<NodeId>,
    /// A parser-inserted script of the document is running, or one it ran: what it writes goes
    /// in where the parser stands.
    pub(crate) writing: bool,
    phase: Phase,
    pub(crate) ready: Ready,
}

impl FrameParse {
    /// Whether the document is read to its end: its deferred scripts may run.
    pub(super) fn is_read(&self) -> bool {
        self.phase >= Phase::Read
    }
}

/// Gives `iframe` a new document read from `markup`, in `encoding`, at `url`: answers it, and
/// whether a parser of its own goes on reading it. One does when the page loads: it reads now as
/// far as the first script, and on from there as the page is pumped. In a page that does not
/// load, the document is read whole at once, its scripts not run, and the caller sees to the
/// frame's `load`.
pub(crate) fn begin(
    context: &mut Context,
    iframe: NodeId,
    markup: &str,
    encoding: &'static Encoding,
    url: Option<Url>,
) -> (NodeId, bool) {
    let (doc, reads) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let doc = state.dom.new_iframe_document(iframe);
        state.dom.set_document_encoding(doc, encoding);
        if let Some(url) = url {
            state.load.frames.move_to(doc, url);
        }
        if let Some(referral) = state.load.frames.arriving.remove(&iframe) {
            state.referrals.insert(doc, referral);
        }
        let reads = state.load.active;
        if reads {
            let mut parser = StreamParser::new(&state.dom, doc);
            parser.feed(markup);
            parser.finish();
            let parse = FrameParse {
                iframe,
                parser: Some(parser),
                pending_scripts: VecDeque::new(),
                stopped_at: None,
                writing: false,
                phase: Phase::Reading,
                ready: Ready::Loading,
            };
            state.load.frame_parses.insert(doc, parse);
        } else {
            state.dom.read_iframe_document(doc, markup);
        }
        (doc, reads)
    };
    if reads {
        read_on(context, doc);
    }
    (doc, reads)
}

/// Gives `iframe` a new XML document of `content_type` parsed from `text`, in `encoding`, at
/// `url`: answers it, and whether its load phases and scripts run through [`FrameParse`].
pub(crate) fn begin_xml(
    context: &mut Context,
    iframe: NodeId,
    text: &str,
    content_type: &str,
    encoding: &'static Encoding,
    url: Option<Url>,
) -> (NodeId, bool) {
    let (doc, reads) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let doc = state.dom.new_iframe_xml_document(iframe, content_type);
        state.dom.set_document_encoding(doc, encoding);
        if let Some(url) = url {
            state.load.frames.move_to(doc, url);
        }
        if let Some(referral) = state.load.frames.arriving.remove(&iframe) {
            state.referrals.insert(doc, referral);
        }
        (doc, state.load.active)
    };
    let (templates, scripts) = with_dom(context, |dom| {
        match crate::xml::read_into(dom, doc, text, reads) {
            Ok(read) => read,
            Err(complaint) => {
                crate::xml::error_into(dom, doc, &complaint);
                (Vec::new(), Vec::new())
            }
        }
    });
    for template in templates {
        crate::bind::template::template_target(context, template);
    }
    if reads {
        let parse = FrameParse {
            iframe,
            parser: None,
            pending_scripts: VecDeque::from(scripts),
            stopped_at: None,
            writing: false,
            phase: Phase::Reading,
            ready: Ready::Loading,
        };
        shared(context)
            .borrow_mut()
            .load
            .frame_parses
            .insert(doc, parse);
        read_on(context, doc);
    }
    (doc, reads)
}

/// The readiness of `doc`: the window's document's, a frame's document's being read, or
/// `complete` for any other.
pub(crate) fn ready_of(state: &State, doc: NodeId) -> Ready {
    if doc == state.dom.document {
        return state.load.ready;
    }
    state
        .load
        .frame_parses
        .get(&doc)
        .map_or(Ready::Complete, |parse| parse.ready)
}

/// Moves each frame's document being read as far as it goes now: answers whether any moved.
pub(super) fn advance(document: &Document, runtime: &mut verve::Runtime) -> bool {
    let docs: Vec<NodeId> = document
        .state
        .borrow()
        .load
        .frame_parses
        .keys()
        .copied()
        .collect();
    let mut did = false;
    for doc in docs {
        did |= advance_one(document, runtime, doc);
    }
    did
}

fn advance_one(document: &Document, runtime: &mut verve::Runtime, doc: NodeId) -> bool {
    {
        // A document no frame shows any more is read no further, and its scripts are dropped.
        let mut state = document.state.borrow_mut();
        let state = &mut *state;
        if !state.load.frame_parses.contains_key(&doc) {
            return false;
        }
        if state.dom.iframe_host(doc).is_none() {
            state.load.frame_parses.remove(&doc);
            state.load.scripts.retain(|script| script.home != doc);
            return true;
        }
    }
    let mut did = false;
    loop {
        let stopped = {
            let mut state = document.state.borrow_mut();
            let held = blocked(&state, doc);
            let parse = state.load.frame_parses.get_mut(&doc);
            parse.and_then(|parse| parse.stopped_at.take_if(|_| !held))
        };
        if let Some(node) = stopped {
            script::parsed(document, runtime, node);
            did = true;
            continue;
        }
        if !read_on(runtime.context(), doc) {
            break;
        }
        did = true;
    }
    did | phases(document, runtime, doc)
}

/// Whether a script of `doc` holds its parser: one it stopped at that has not run yet.
fn blocked(state: &State, doc: NodeId) -> bool {
    state
        .load
        .scripts
        .iter()
        .any(|script| script.home == doc && script.flow == Flow::Blocking)
}

/// Reads `doc` on to its next script, or to its end, unless a script holds its parser or the
/// parser stopped at one not dealt with yet. Runs nothing. Answers whether it read.
fn read_on(context: &mut Context, doc: NodeId) -> bool {
    let parser = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let held = blocked(&state, doc);
        match state.load.frame_parses.get_mut(&doc) {
            Some(parse) if !held && parse.stopped_at.is_none() => {
                if let Some(parser) = parse.parser.take() {
                    Some(parser)
                } else if parse.phase < Phase::Read {
                    if let Some(next) = parse.pending_scripts.pop_front() {
                        parse.stopped_at = Some(next);
                    } else {
                        parse.phase = Phase::Read;
                    }
                    return true;
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    let Some(mut parser) = parser else {
        return false;
    };
    let step = with_dom(context, |dom| parser.step(dom));
    let state = shared(context);
    let mut state = state.borrow_mut();
    // What was read may have taken the frame away.
    let Some(parse) = state.load.frame_parses.get_mut(&doc) else {
        return true;
    };
    match step {
        Step::Script(node) => {
            parse.parser = Some(parser);
            parse.stopped_at = Some(node);
        }
        // The whole of the markup was given: nothing more comes.
        Step::NeedMore | Step::Done => parse.phase = Phase::Read,
    }
    true
}

/// `interactive`, `DOMContentLoaded`, `complete` and the `load`s of `doc`, each when it is time.
fn phases(document: &Document, runtime: &mut verve::Runtime, doc: NodeId) -> bool {
    let Some((phase, ready)) = progress(document, doc) else {
        return false;
    };
    let mut did = false;
    if phase >= Phase::Read && ready == Ready::Loading {
        set(document, doc, |parse| parse.ready = Ready::Interactive);
        fire_on_document(runtime.context(), doc, "readystatechange", false);
        did = true;
    }
    let deferred = {
        let state = document.state.borrow();
        let load = &state.load;
        (load.scripts.iter()).any(|script| script.home == doc && script.flow == Flow::Defer)
    };
    if phase == Phase::Read && !deferred && progress(document, doc).is_some() {
        set(document, doc, |parse| parse.phase = Phase::Interactive);
        fire_on_document(runtime.context(), doc, "DOMContentLoaded", true);
        did = true;
    }
    let done = progress(document, doc)
        .is_some_and(|(phase, ready)| phase == Phase::Interactive && ready == Ready::Interactive)
        && !holds_load(&document.state.borrow(), doc);
    if done {
        set(document, doc, |parse| parse.ready = Ready::Complete);
        let context = runtime.context();
        fire_on_document(context, doc, "readystatechange", false);
        fire_on_window(context, doc, "load");
        let parse = document.state.borrow_mut().load.frame_parses.remove(&doc);
        if let Some(parse) = parse
            && crate::bind::node::read_dom(context, |dom| dom.iframe_document(parse.iframe))
                == Some(doc)
        {
            super::frames::fire_load(context, parse.iframe);
        }
        did = true;
    }
    did
}

/// Where `doc`'s load is, while it is read.
fn progress(document: &Document, doc: NodeId) -> Option<(Phase, Ready)> {
    let state = document.state.borrow();
    let parse = state.load.frame_parses.get(&doc)?;
    Some((parse.phase, parse.ready))
}

fn set(document: &Document, doc: NodeId, change: impl FnOnce(&mut FrameParse)) {
    if let Some(parse) = document.state.borrow_mut().load.frame_parses.get_mut(&doc) {
        change(parse);
    }
}

/// Whether something of `doc` holds its `load`: a script of its own, a subresource one of its
/// elements asked for, or one of its own frames still loading.
fn holds_load(state: &State, doc: NodeId) -> bool {
    let load = &state.load;
    let ours = |node: NodeId| state.dom.node_document(node) == doc;
    load.scripts.iter().any(|script| script.home == doc)
        || (load.waiting.values())
            .any(|wait| wait.node().is_some_and(ours) && wait.holds_load(&state.images))
        || (load.frame_parses.values()).any(|parse| ours(parse.iframe))
}

/// Fires `kind` at the frame's document `doc`, in its window's realm. A document whose realm was
/// never made has no listener to hear it.
fn fire_on_document(context: &mut Context, doc: NodeId, kind: &str, bubbles: bool) {
    let world = shared(context).borrow().load.frames.world_of(doc);
    let Some(world) = world else {
        return;
    };
    verve::in_world(context, world, |context| {
        let init = [("bubbles", bubbles.into())];
        let outcome = events::fire_at(context, doc, "Event", kind, &init, true);
        script::heard(context, outcome);
    });
}

/// Fires `kind` at the window of the frame's document `doc`.
fn fire_on_window(context: &mut Context, doc: NodeId, kind: &str) {
    let world = shared(context).borrow().load.frames.world_of(doc);
    let Some(world) = world else {
        return;
    };
    verve::in_world(context, world, |context| {
        let window: JsValue = context.global_object().into();
        let outcome = events::fire(context, &window, "Event", kind, &[]);
        script::heard(context, outcome);
    });
}

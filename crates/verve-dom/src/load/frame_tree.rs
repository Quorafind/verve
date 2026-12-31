//! The page's frames as an embedder that shows them sees them (Electron's `webFrameMain`,
//! `docs/frames.md` step 7): each browsing context an `<iframe>` has gets a number of its own, and
//! what happens to it (made, sent somewhere, loaded, refused, gone) is said among the page's load
//! events, in the order it happened.

use std::collections::HashMap;

use super::LoadEvent;
use crate::dom::NodeId;
use crate::state::State;

/// What happened to a frame of the page.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum FrameEvent {
    /// The `<iframe>` got a browsing context, numbered `frame`, in the frame `parent` (`None`: the
    /// window's); `name` is its `<iframe>`'s `name`.
    Created {
        frame: u32,
        parent: Option<u32>,
        name: String,
    },
    /// The frame shows the document that came from `url`, answered with `status`, of origin
    /// `origin` (`"null"` for an opaque one); `name` is its `<iframe>`'s `name` now. The frames
    /// the document it showed had are gone.
    Navigated {
        frame: u32,
        url: String,
        origin: String,
        status: u16,
        name: String,
    },
    /// The frame's document is in: its `<iframe>` heard `load`.
    Loaded { frame: u32 },
    /// What the frame was sent to, `url`, is not shown: `code` and `description` say why, as
    /// Chromium's net errors do (`-27`, `ERR_BLOCKED_BY_RESPONSE`, for a frame its headers refuse).
    Failed {
        frame: u32,
        code: i32,
        description: String,
        url: String,
    },
    /// The frame's `<iframe>` left the document, or the document it was in went away: the frame
    /// is gone.
    Gone { frame: u32 },
}

/// The numbers of the frames.
#[derive(Debug, Default)]
pub(crate) struct FrameNumbers {
    /// Each `<iframe>` that has a browsing context, with its frame's number and its parent
    /// frame's.
    of: HashMap<NodeId, (u32, Option<u32>)>,
    next: u32,
}

impl FrameNumbers {
    /// Lets go of the numbers of `<iframe>`s that were freed (their frames were said gone when
    /// they left the document).
    pub(crate) fn forget(&mut self, gone: &std::collections::HashSet<NodeId>) {
        self.of.retain(|iframe, _| !gone.contains(iframe));
    }
}

impl State {
    /// The number of the frame of `iframe`, which is given one (and said to be made) if it has
    /// none yet; `None` for an `<iframe>` out of the document.
    pub(crate) fn frame_number(&mut self, iframe: NodeId) -> Option<u32> {
        if let Some((number, _)) = self.load.numbers.of.get(&iframe) {
            return Some(*number);
        }
        if !self.dom.is_connected_iframe(iframe) {
            return None;
        }
        let doc = self.dom.node_document(iframe);
        let parent = match self.dom.iframe_host(doc) {
            Some(host) => Some(self.frame_number(host)?),
            None if doc == self.dom.document => None,
            None => return None,
        };
        let numbers = &mut self.load.numbers;
        numbers.next += 1;
        let frame = numbers.next;
        numbers.of.insert(iframe, (frame, parent));
        let name = self.dom.get_attr(iframe, "name").unwrap_or_default();
        self.say_frame(FrameEvent::Created {
            frame,
            parent,
            name,
        });
        Some(frame)
    }

    /// The `<iframe>` whose frame is numbered `frame`.
    pub(crate) fn numbered_frame(&self, frame: u32) -> Option<NodeId> {
        let numbers = &self.load.numbers.of;
        numbers
            .iter()
            .find_map(|(iframe, (number, _))| (*number == frame).then_some(*iframe))
    }

    /// The frame a link's `target` or `window.open` names: the first made of the page's.
    pub(crate) fn frame_named(&self, name: &str) -> Option<NodeId> {
        let numbers = self.load.numbers.of.iter();
        numbers
            .filter(|(iframe, _)| self.dom.get_attr(**iframe, "name").as_deref() == Some(name))
            .min_by_key(|(_, (number, _))| *number)
            .map(|(iframe, _)| *iframe)
    }

    /// `iframe` shows `doc`, which came from `url` with `status`: the frames of the document it
    /// showed are gone. Said before the frames `doc` has already made, as Chromium commits a
    /// document before its frames are made.
    pub(crate) fn frame_navigated(&mut self, iframe: NodeId, doc: NodeId, url: &str, status: u16) {
        let Some(frame) = self.frame_number(iframe) else {
            return;
        };
        let stale: Vec<u32> = self
            .load
            .numbers
            .of
            .iter()
            .filter(|(inner, (_, parent))| {
                *parent == Some(frame) && self.dom.node_document(**inner) != doc
            })
            .map(|(_, (number, _))| *number)
            .collect();
        for number in stale {
            self.frame_gone(number);
        }
        let event = FrameEvent::Navigated {
            frame,
            url: url.to_owned(),
            origin: self.document_origin(doc),
            status,
            name: self.dom.get_attr(iframe, "name").unwrap_or_default(),
        };
        let events = &mut self.load.events;
        let made_already = events.iter().position(|event| {
            matches!(event, LoadEvent::Frame(FrameEvent::Created { parent, .. })
                if *parent == Some(frame))
        });
        match made_already {
            Some(at) => events.insert(at, LoadEvent::Frame(event)),
            None => events.push(LoadEvent::Frame(event)),
        }
    }

    /// `iframe` heard `load`.
    pub(crate) fn frame_loaded(&mut self, iframe: NodeId) {
        if let Some(frame) = self.frame_number(iframe) {
            self.say_frame(FrameEvent::Loaded { frame });
        }
    }

    /// What `iframe` was sent to, `url`, is not shown, for the net error `code`, `description`.
    pub(crate) fn frame_failed(
        &mut self,
        iframe: NodeId,
        (code, description): (i32, &str),
        url: &str,
    ) {
        if let Some(frame) = self.frame_number(iframe) {
            self.say_frame(FrameEvent::Failed {
                frame,
                code,
                description: description.to_owned(),
                url: url.to_owned(),
            });
        }
    }

    /// The frames of the `<iframe>`s in `discarded`, and of those no longer in the document, are
    /// gone.
    pub(crate) fn frames_discarded(&mut self, discarded: &[NodeId]) {
        let gone: Vec<u32> = self
            .load
            .numbers
            .of
            .iter()
            .filter(|(iframe, _)| {
                discarded.contains(iframe) || !self.dom.is_connected_iframe(**iframe)
            })
            .map(|(_, (number, _))| *number)
            .collect();
        for number in gone {
            self.frame_gone(number);
        }
    }

    /// The frame `frame` is gone, and the frames in it before it.
    fn frame_gone(&mut self, frame: u32) {
        let inner: Vec<u32> = (self.load.numbers.of.values())
            .filter(|(_, parent)| *parent == Some(frame))
            .map(|(number, _)| *number)
            .collect();
        for number in inner {
            self.frame_gone(number);
        }
        let numbers = &mut self.load.numbers.of;
        let before = numbers.len();
        numbers.retain(|_, (number, _)| *number != frame);
        if numbers.len() != before {
            self.say_frame(FrameEvent::Gone { frame });
        }
    }

    fn say_frame(&mut self, event: FrameEvent) {
        self.load.events.push(LoadEvent::Frame(event));
    }
}

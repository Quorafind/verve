//! What the drawer is told of the document: a snapshot and what changed since the last one.

use std::sync::Arc;

use crate::{Document, NodeId, Snapshot, SnapshotData, canvas};

/// What changed since the drawer last asked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// Every node changed — its own state (attributes, classes, text, value) or its children.
    pub nodes: Vec<NodeId>,
    /// Every node whose computed style is not what it was.
    pub restyled: Vec<NodeId>,
    /// The partitions with something new to draw: for each changed or restyled node, the
    /// partition it is in (and its parent's, for a node that came or went).
    pub partitions: Vec<NodeId>,
    /// Nodes freed by [`Document::sweep`]: forget what was kept against them.
    pub removed: Vec<NodeId>,
    /// The stylesheets changed, so every style was worked out again.
    pub restyled_all: bool,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
            && self.restyled.is_empty()
            && self.removed.is_empty()
            && !self.restyled_all
    }

    /// Adds what `later` says changed after this: the lists of nodes stay sorted and without
    /// repeats, and `removed` is the two in order.
    pub fn merge(&mut self, later: Changes) {
        for (mine, theirs) in [
            (&mut self.nodes, later.nodes),
            (&mut self.restyled, later.restyled),
            (&mut self.partitions, later.partitions),
        ] {
            mine.extend(theirs);
            mine.sort_unstable();
            mine.dedup();
        }
        self.removed.extend(later.removed);
        self.restyled_all |= later.restyled_all;
    }
}

/// A snapshot and what changed since the last: [`Document::update`]'s answer.
pub struct Update {
    pub snapshot: Snapshot,
    pub changes: Changes,
}

impl Document {
    /// On a page that beats its own frames ([`crate::FrameClock::Timer`]): asks for the frame that
    /// moves what a restyle began that no change of the DOM brought, as a style does when the
    /// pointer enters an element, the viewport or the colour scheme changes, or a constructed
    /// sheet is edited. A frame is asked for only while something is moving, and never for a page
    /// that is hidden.
    pub fn wake_frames(&self, runtime: &mut verve::Runtime) {
        let timer = self.state.borrow().frame_clock == crate::FrameClock::Timer;
        if timer && self.wants_frame() {
            crate::bind::window::schedule_frame(runtime.context());
        }
    }

    /// Brings styles, images, and canvases up to date and reports whether any document change is
    /// pending for the next [`Document::update`].
    pub fn has_pending_update(&self) -> bool {
        self.absorb();
        self.sync_images();
        self.commit_canvases();
        let view = self.view.borrow();
        !view.carried.is_empty()
            || !view.changed.is_empty()
            || !view.restyled.is_empty()
            || !view.removed.is_empty()
            || view.restyled_all
    }

    /// Brings the styles up to date and answers a snapshot, with what changed since the last
    /// update. That includes what [`Document::set_layout_provider`]'s layout took on the way.
    pub fn update(&self) -> Update {
        let mut update = self.take_update();
        let mut carried = std::mem::take(&mut self.view.borrow_mut().carried);
        carried.merge(std::mem::take(&mut update.changes));
        update.changes = carried;
        update
    }

    /// [`Document::update`] without what an earlier layout took, which the caller keeps.
    pub(crate) fn take_update(&self) -> Update {
        self.absorb();
        self.sync_images();
        self.commit_canvases();
        let cached = self.view.borrow_mut().cached_snapshot.take();
        let reuse = {
            let state = self.state.borrow();
            let view = self.view.borrow();
            let clean = view.changed.is_empty()
                && view.restyled.is_empty()
                && view.removed.is_empty()
                && !view.restyled_all;
            cached.and_then(|(key, snap)| {
                (clean
                    && state.layout_key() == key
                    && state.scroll_offsets == snap.scroll_offsets
                    && state.env.device_pixel_ratio == snap.device_pixel_ratio)
                    .then_some(snap)
            })
        };
        let snapshot = reuse.unwrap_or_else(|| self.snapshot());
        let mut view = self.view.borrow_mut();
        let mut nodes: Vec<NodeId> = view.changed.drain().collect();
        nodes.sort_unstable();
        let mut restyled: Vec<NodeId> = view.restyled.drain().collect();
        restyled.sort_unstable();
        let mut partitions: Vec<NodeId> = view.partitions.drain().collect();
        partitions.sort_unstable();
        let changes = Changes {
            nodes,
            restyled,
            partitions,
            removed: std::mem::take(&mut view.removed),
            restyled_all: std::mem::take(&mut view.restyled_all),
        };
        Update { snapshot, changes }
    }

    /// A snapshot of the document and its styles, without taking what changed.
    pub fn snapshot(&self) -> Snapshot {
        self.absorb();
        let state = self.state.borrow();
        let view = self.view.borrow();
        Snapshot(Arc::new(SnapshotData {
            dom: state.dom.clone(),
            styles: view.computed.clone(),
            revision: state.layout_key().0,
            viewport: state.layout_key().1,
            device_pixel_ratio: state.env.device_pixel_ratio,
            url: state.url.to_string(),
            scroll_offsets: state.scroll_offsets.clone(),
            media: state.media.snapshot(),
            canvases: canvas::snapshot_canvases(&state),
            images: state.images.snapshot(),
            image_sources: state.images.sources(),
            base_url: state.base_url().to_string(),
            pseudo: view.computed.pseudo().clone(),
            scroll_animations: Arc::new(state.animations.scroll_animations()),
        }))
    }
}

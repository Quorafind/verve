//! What the drawer reads of the document: the arena and every node's computed style, as they
//! were when the snapshot was taken.

use std::collections::HashMap;
use std::sync::Arc;

use crate::canvas;
use crate::css::{Computed, PseudoBox, PseudoElement, ScrollAnimSpec, Style};
use crate::dom::{Dom, NodeId};
use crate::media::MediaState;

/// What the drawer reads: the document and every node's style, as they were when it was taken.
/// Cheap to take and to clone — the nodes and styles are shared with the document's own until
/// they change — and `Send`, for a drawer on another thread.
#[derive(Clone)]
pub struct Snapshot(pub(crate) Arc<SnapshotData>);

pub struct SnapshotData {
    pub dom: Dom,
    pub styles: Computed,
    /// Moves whenever anything here may have changed.
    pub revision: u64,
    pub viewport: (f32, f32),
    pub device_pixel_ratio: f32,
    pub url: String,
    pub scroll_offsets: std::collections::HashMap<NodeId, [f32; 2]>,
    /// 活跃媒体代的元数据；移除、空源和回收的节点不在这里，不保存像素。
    pub media: HashMap<NodeId, MediaState>,
    /// Each canvas's last committed frame: premultiplied RGBA8, row-major, `width * 4` stride.
    pub canvases: HashMap<NodeId, canvas::CanvasFrame>,
    /// Each image the page has bytes for, by resolved address, for the drawer to decode.
    pub images: HashMap<String, canvas::ImageBytes>,
    /// The address each `<img>` shows now and the pixel density of that source (`srcset`).
    pub image_sources: HashMap<NodeId, (String, f32)>,
    /// The address relative URLs in styles are resolved against.
    pub base_url: String,
    /// The generated boxes — an element's `::before`, `::after` — and the styles of the parts
    /// that are no boxes of their own: `::placeholder`, `::selection`, a scrollbar's thumb.
    /// They are not in the DOM, as in a browser.
    pub pseudo: Arc<HashMap<(NodeId, PseudoElement), PseudoBox>>,
    /// Active scroll-driven CSS animations (`animation-timeline: scroll(...)`).
    pub scroll_animations: Arc<Vec<ScrollAnimSpec>>,
}

impl std::ops::Deref for Snapshot {
    type Target = SnapshotData;

    fn deref(&self) -> &SnapshotData {
        &self.0
    }
}

impl Snapshot {
    /// Returns a cloned snapshot with `overrides` merged into its computed styles.
    pub fn with_style_overrides(&self, overrides: &HashMap<NodeId, Style>) -> Self {
        if overrides.is_empty() {
            return self.clone();
        }
        let mut styles = self.styles.clone();
        styles.apply_overrides(overrides);
        Snapshot(Arc::new(SnapshotData {
            dom: self.dom.clone(),
            styles,
            revision: self.revision,
            viewport: self.viewport,
            device_pixel_ratio: self.device_pixel_ratio,
            url: self.url.clone(),
            scroll_offsets: self.scroll_offsets.clone(),
            media: self.media.clone(),
            canvases: self.canvases.clone(),
            images: self.images.clone(),
            image_sources: self.image_sources.clone(),
            base_url: self.base_url.clone(),
            pseudo: self.pseudo.clone(),
            scroll_animations: self.scroll_animations.clone(),
        }))
    }

    /// Drops heavy media payloads (`canvases`, `images`, `image_sources`, `scroll_animations`)
    /// that UI-side views never read, preventing old canvas pixel buffers and raw image bytes from
    /// staying alive across frames or channels.
    pub fn without_media_payloads(self) -> Self {
        if self.canvases.is_empty()
            && self.images.is_empty()
            && self.image_sources.is_empty()
            && self.scroll_animations.is_empty()
        {
            return self;
        }
        match Arc::try_unwrap(self.0) {
            Ok(mut data) => {
                data.canvases.clear();
                data.canvases.shrink_to_fit();
                data.images.clear();
                data.images.shrink_to_fit();
                data.image_sources.clear();
                data.image_sources.shrink_to_fit();
                data.scroll_animations = Arc::new(Vec::new());
                Snapshot(Arc::new(data))
            }
            Err(shared) => Snapshot(Arc::new(SnapshotData {
                dom: shared.dom.clone(),
                styles: shared.styles.clone(),
                revision: shared.revision,
                viewport: shared.viewport,
                device_pixel_ratio: shared.device_pixel_ratio,
                url: shared.url.clone(),
                scroll_offsets: shared.scroll_offsets.clone(),
                media: shared.media.clone(),
                canvases: HashMap::new(),
                images: HashMap::new(),
                image_sources: HashMap::new(),
                base_url: shared.base_url.clone(),
                pseudo: shared.pseudo.clone(),
                scroll_animations: Arc::new(Vec::new()),
            })),
        }
    }

    /// A node's computed value of `property`.
    pub fn style(&self, node: NodeId, property: &str) -> Option<&str> {
        self.node_style(node)
            .and_then(|style| style.get(property))
            .map(String::as_str)
    }

    /// The computed style map of `node` (regular or generated pseudo-element), looked up once.
    pub fn node_style(&self, node: NodeId) -> Option<&Style> {
        self.node_style_arc(node).map(|style| &**style)
    }

    /// The shared `Arc<Style>` of `node` (regular or generated pseudo-element).
    pub fn node_style_arc(&self, node: NodeId) -> Option<&Arc<Style>> {
        if crate::dom::is_pseudo_node(node) {
            return self
                .pseudo_source(node)
                .and_then(|key| self.pseudo.get(&key))
                .map(|made| &made.style);
        }
        self.styles.style_arc(node)
    }

    /// The parent of a node, and of a generated box (see [`crate::dom::pseudo_node`]) the element
    /// it is made for: what style is inherited from.
    pub fn parent_of(&self, id: NodeId) -> Option<NodeId> {
        match self.dom.get(id) {
            Some(found) => found.parent(),
            None => self.pseudo_source(id).map(|(source, _)| source),
        }
    }

    /// The element and the part (`::before` or `::after`) a generated box's id stands for (see
    /// [`crate::dom::pseudo_node`]): what `style` reads for it. `None` for a node's id.
    pub fn pseudo_source(&self, id: NodeId) -> Option<(NodeId, PseudoElement)> {
        let (index, part) = crate::dom::pseudo_place(id)?;
        Some((self.dom.id_at(index)?, part))
    }

    /// Whether the node is drawn at all: connected, and neither it nor anything it is in
    /// `display: none`.
    pub fn is_rendered(&self, node: NodeId) -> bool {
        let mut at = Some(node);
        while let Some(id) = at {
            if self.styles.get(id, "display") == Some("none") {
                return false;
            }
            at = self.dom.parent(id);
        }
        self.dom.is_connected(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::{CanvasFrame, ImageBytes};

    fn sample_snapshot() -> Snapshot {
        let dom = Dom::new();
        let node = dom.body;
        Snapshot(Arc::new(SnapshotData {
            dom,
            styles: Computed::default(),
            revision: 42,
            viewport: (800., 600.),
            device_pixel_ratio: 1.,
            url: "https://example.test/".to_owned(),
            scroll_offsets: HashMap::new(),
            media: HashMap::new(),
            canvases: [(
                node,
                CanvasFrame {
                    width: 2,
                    height: 2,
                    generation: 1,
                    pixels: Arc::from([255u8; 16]),
                },
            )]
            .into(),
            images: [(
                "https://example.test/a.png".to_owned(),
                ImageBytes {
                    mime: Some("image/png".to_owned()),
                    bytes: Arc::from(&b"png"[..]),
                    natural: (2, 2),
                },
            )]
            .into(),
            image_sources: [(node, ("https://example.test/a.png".to_owned(), 1.))].into(),
            base_url: "https://example.test/".to_owned(),
            pseudo: Arc::new(HashMap::new()),
            scroll_animations: Arc::new(Vec::new()),
        }))
    }

    #[test]
    fn without_media_payloads_strips_heavy_fields_for_unique_and_shared_snapshots() {
        let unique = sample_snapshot().without_media_payloads();
        assert_eq!(unique.revision, 42);
        assert_eq!(unique.url, "https://example.test/");
        assert!(unique.canvases.is_empty());
        assert!(unique.images.is_empty());
        assert!(unique.image_sources.is_empty());
        assert!(unique.scroll_animations.is_empty());

        let original = sample_snapshot();
        let stripped = original.clone().without_media_payloads();
        assert!(stripped.canvases.is_empty());
        assert!(stripped.images.is_empty());
        assert!(stripped.image_sources.is_empty());
        assert!(stripped.scroll_animations.is_empty());
        assert_eq!(original.canvases.len(), 1);
        assert_eq!(original.images.len(), 1);
    }
}

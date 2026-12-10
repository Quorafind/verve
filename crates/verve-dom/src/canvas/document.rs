//! The document's side of canvases and images: what a frame does for them, and the entry points
//! the embedder's loader answers through.

use std::sync::Arc;

use crate::Document;
use crate::canvas::image::{Keep, Status, image_size};
use crate::canvas::img::{self, UNDECODABLE, UNFETCHABLE};
use crate::canvas::sources;
use crate::css::PseudoElement;

impl Document {
    /// Reads what the images this frame's changes name: an `<img>` whose `src` moved is a load,
    /// and images no element names any more are dropped.
    pub(crate) fn sync_images(&self) {
        let (mut imgs, wanted) = {
            let state = self.state.borrow();
            let view = self.view.borrow();
            let mut imgs = Vec::new();
            let mut wanted = Vec::new();
            let base = state.base_url().to_string();
            let dpr = state.env.device_pixel_ratio;
            for &id in view.changed.iter().chain(view.restyled.iter()) {
                let Some(node) = state.dom.get(id) else {
                    continue;
                };
                match node.tag() {
                    Some("img") => imgs.push(id),
                    Some("picture") => push_picture_imgs(&state.dom, id, &mut imgs),
                    Some("source") => {
                        if let Some(parent) = state
                            .dom
                            .parent(id)
                            .filter(|p| state.dom.get(*p).and_then(|n| n.tag()) == Some("picture"))
                        {
                            push_picture_imgs(&state.dom, parent, &mut imgs);
                        }
                    }
                    _ => {}
                }
                for property in [
                    "background-image",
                    "list-style-image",
                    "mask-image",
                    "border-image-source",
                ] {
                    let value = view.computed.get(id, property).unwrap_or_default();
                    wanted.extend(sources::css_urls_for(&base, value, dpr));
                }
                // The pictures of a generated box (Obsidian's icons are masks on `::before`).
                for part in [PseudoElement::Before, PseudoElement::After] {
                    if let Some(made) = view.computed.pseudo().get(&(id, part)) {
                        for property in ["background-image", "mask-image", "border-image-source"] {
                            let value = made.style.get(property).map_or("", String::as_str);
                            wanted.extend(sources::css_urls_for(&base, value, dpr));
                        }
                    }
                }
                if node.tag() == Some("video")
                    && let Some(poster) = node.attr("poster")
                {
                    wanted.extend(sources::resolve_against(&base, poster));
                }
            }
            (imgs, wanted)
        };
        if imgs.is_empty() && wanted.is_empty() {
            return;
        }
        imgs.sort_unstable();
        imgs.dedup();
        let mut state = self.state.borrow_mut();
        for node in imgs {
            img::sync(&mut state, node);
        }
        for url in wanted {
            // Asked for by a style from now on, whoever else names the bytes.
            let first = state.images.asked.insert(url.clone());
            if state.images.has(&url) {
                state.images.keep_always(&url);
            } else if first && !state.images.failed.contains(&url) {
                // A `data:` address is read here, the others are asked of the loader.
                if img::start_load(&mut state, &url, Keep::Always) == Status::Loaded {
                    state.touch();
                }
            }
        }
        state.images.retain_referenced();
    }

    /// Hands the drawer the canvases painted since the last frame, as changes of their nodes. A
    /// drawer that lays the page out itself calls it before the layout, so that a canvas redrawn
    /// by a task is laid out with its new surface.
    pub fn commit_canvases(&self) {
        let committed = crate::canvas::commit(&mut self.state.borrow_mut());
        let state = self.state.borrow();
        let mut view = self.view.borrow_mut();
        for node in committed.into_iter().filter(|node| state.dom.exists(*node)) {
            view.changed.insert(node);
            view.partitions.insert(state.dom.partition_of(node));
        }
    }

    /// Monotonic counter bumped whenever the document's stored image bytes change.
    pub fn images_generation(&self) -> u64 {
        self.state.borrow().images.generation()
    }

    /// Captures only the current image bytes, committed canvas frames, and viewport without
    /// cloning the DOM tree or computed style tables.
    pub fn media_state(
        &self,
    ) -> (
        std::collections::HashMap<String, crate::canvas::ImageBytes>,
        std::collections::HashMap<crate::NodeId, crate::canvas::CanvasFrame>,
        (f32, f32),
    ) {
        let state = self.state.borrow();
        (
            state.images.snapshot(),
            crate::canvas::snapshot_canvases(&state),
            state.layout_key().1,
        )
    }

    /// An image's bytes, from the embedder's loader (the answer to a [`Request::Image`](crate::Request::Image)):
    /// what `<img>` reports from now on and what `drawImage` decodes. The elements naming
    /// `url` get `load`, or `error` when the bytes are no image, and their `decode()` promises
    /// settle.
    pub fn set_image_bytes(
        &self,
        runtime: &mut verve::Runtime,
        url: &str,
        mime: Option<&str>,
        bytes: Arc<[u8]>,
    ) {
        let t0 = crate::img_trace::enabled().then(std::time::Instant::now);
        let byte_len = bytes.len();
        let (waiting, failure) = {
            let mut state = self.state.borrow_mut();
            let Some(natural) = image_size(&bytes) else {
                if let Some(t0) = t0 {
                    crate::img_trace::log(
                        "IMG_SET",
                        format_args!(
                            "ok=0 size_ms={:.2} kb={:.1} url={}",
                            t0.elapsed().as_secs_f64() * 1000.0,
                            byte_len as f64 / 1024.0,
                            crate::img_trace::short_url(url),
                        ),
                    );
                }
                state.images.mark_failed(url);
                let waiting = img::settle(&mut state, url, Status::Broken);
                drop(state);
                self.state.borrow_mut().touch();
                img::deliver(runtime.context(), waiting, Some(UNDECODABLE));
                return;
            };
            if let Some(t0) = t0 {
                crate::img_trace::log(
                    "IMG_SET",
                    format_args!(
                        "ok=1 size_ms={:.2} nat={}x{} kb={:.1} url={}",
                        t0.elapsed().as_secs_f64() * 1000.0,
                        natural.0,
                        natural.1,
                        byte_len as f64 / 1024.0,
                        crate::img_trace::short_url(url),
                    ),
                );
            }
            let named = state
                .images
                .nodes
                .values()
                .any(|img| img.url.as_deref() == Some(url));
            // A `url()` or `poster` asked for these bytes too, and is never asked again.
            let keep = if named && !state.images.asked.contains(url) {
                Keep::WhileNamed
            } else {
                Keep::Always
            };
            state
                .images
                .insert_with_size(url, mime.map(str::to_owned), bytes, Some(natural), keep);
            #[cfg(feature = "canvas")]
            if img::is_cross_origin(&state.url, url) {
                state.images.mark_tainted(url);
            }
            (img::settle(&mut state, url, Status::Loaded), None)
        };
        // The pictures a layout was made without are here now.
        self.state.borrow_mut().touch();
        img::deliver(runtime.context(), waiting, failure);
    }

    /// The loader could not fetch an image: the elements naming `url` get `error`, and their
    /// `decode()` promises reject with an `EncodingError`.
    pub fn fail_image(&self, runtime: &mut verve::Runtime, url: &str) {
        let waiting = {
            let mut state = self.state.borrow_mut();
            state.images.mark_failed(url);
            img::settle(&mut state, url, Status::Broken)
        };
        self.state.borrow_mut().touch();
        img::deliver(runtime.context(), waiting, Some(UNFETCHABLE));
    }

    /// A page's `@font-face` bytes under the family it declared, for canvas text to draw with.
    #[cfg(feature = "canvas")]
    pub fn add_web_font(
        &self,
        family: &str,
        descriptors: &crate::canvas::FontFaceRule,
        bytes: Arc<[u8]>,
    ) {
        let mut state = self.state.borrow_mut();
        let fonts = state
            .canvas
            .fonts
            .get_or_insert_with(crate::canvas::FontStack::system);
        fonts.add_web_font(family, descriptors, bytes);
    }
}

fn push_picture_imgs(dom: &crate::dom::Dom, picture: crate::NodeId, out: &mut Vec<crate::NodeId>) {
    for &child in dom.children(picture) {
        if dom.get(child).and_then(|n| n.tag()) == Some("img") {
            out.push(child);
        }
    }
}

//! The document's side of canvases and images: what a frame does for them, and the entry points
//! the embedder's loader answers through.

use std::sync::Arc;

use crate::canvas::image::{Keep, Status, image_size};
use crate::canvas::img::{self, UNDECODABLE, UNFETCHABLE};
use crate::canvas::sources;
use crate::css::PseudoElement;
use crate::{BoxAnswer, BoxQuery, Document, NodeId, Rect};

impl Document {
    /// Reads what the images this frame's changes name: an `<img>` whose `src` moved is a load,
    /// and images no element names any more are dropped.
    pub(crate) fn sync_images(&self) {
        let (mut imgs, wanted) = {
            let state = self.state.borrow();
            let view = self.view.borrow();
            if view.changed.is_empty() && view.restyled.is_empty() {
                return;
            }
            let mut imgs = Vec::new();
            let mut wanted = Vec::new();
            let base = std::cell::LazyCell::new(|| state.base_url());
            let dpr = state.env.device_pixel_ratio;
            let add_css = |wanted: &mut Vec<String>, value: &str| {
                wanted.extend(
                    sources::css_image_candidates(value, dpr)
                        .filter_map(|raw| img::resolve(&base, &raw)),
                );
            };
            // 同一节点的属性与样式可能同时变化。保留首次遇到的请求顺序。
            for &id in view
                .changed
                .iter()
                .chain(view.restyled.difference(&view.changed))
            {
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
                    add_css(&mut wanted, value);
                }
                // The pictures of a generated box (Obsidian's icons are masks on `::before`).
                for part in [PseudoElement::Before, PseudoElement::After] {
                    if let Some(made) = view.computed.pseudo().get(&(id, part)) {
                        for property in ["background-image", "mask-image", "border-image-source"] {
                            let value = made.style.get(property).map_or("", String::as_str);
                            add_css(&mut wanted, value);
                        }
                    }
                }
                if node.tag() == Some("video")
                    && let Some(poster) = node.attr("poster")
                {
                    wanted.extend(img::resolve(&base, poster));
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
                if img::start_load(&mut state, &url, Keep::Always, true) == Status::Loaded {
                    state.touch();
                }
            }
        }
        state.images.retain_referenced();
    }

    /// 仅在布局或滚动位置有变化时检查尚未发出的图片。读几何可能触发布局，
    /// 因此必须先释放状态借用，等所有目标采样结束后再统一入队。
    pub(crate) fn resume_lazy_images(&self) {
        {
            let state = self.state.borrow();
            if state.images.deferred.is_empty() {
                return;
            }
            if let Some((key, generation)) = state.images.deferred_layout
                && key == state.layout_key()
            {
                // 仅滚动或丢弃布局不会让离树图片重新挂载。新候选会清空标记，
                // 重新挂载会改变布局键。保留 stale，后续同步几何读取仍须刷新。
                if (!state.rects_stale && generation == state.observer_layout_gen)
                    || !state
                        .images
                        .deferred
                        .iter()
                        .any(|&id| state.dom.is_connected(id))
                {
                    return;
                }
            }
        }
        let (mark, area, hook, no_provider, mut nodes) = {
            let state = self.laid();
            let viewport = Rect::new(0., 0., state.env.width, state.env.height);
            (
                (state.layout_key(), state.observer_layout_gen),
                image_prefetch_area(viewport),
                state.box_query_hook.clone(),
                state.layout_hook.is_none(),
                state
                    .images
                    .deferred
                    .iter()
                    .copied()
                    .filter(|&node| state.dom.is_connected(node))
                    .map(|node| (node, state.rects.get(&node).copied()))
                    .collect::<Vec<_>>(),
            )
        };
        // 布局已是最新的。直接批量查询盒子，避免每张图重新进入布局提供者。
        nodes.retain(|&(node, cached)| {
            if no_provider && cached.is_none() {
                return true;
            }
            let rect = cached.or_else(|| match hook.as_ref()?(BoxQuery::Rect(node)) {
                BoxAnswer::Rect(found) => found,
                _ => None,
            });
            let Some(rect) = rect else { return false };
            rect.intersection(&area)
                .is_some_and(|visible| self.near_frame(node, visible))
        });
        let mut state = self.state.borrow_mut();
        state.images.deferred_layout = Some(mark);
        for (node, ..) in nodes {
            img::resume(&mut state, node);
        }
    }

    fn near_frame(&self, node: NodeId, mut visible: Rect) -> bool {
        // 所有坐标均相对顶层视口，子文档还须落在各层宿主的内容盒附近。
        let hosts = {
            let state = self.state.borrow();
            let doc = state.dom.node_document(node);
            if doc == state.dom.document {
                return true;
            }
            if !state.fully_active(doc) {
                return false;
            }
            state
                .frame_ancestors(node)
                .into_iter()
                .filter_map(|doc| state.dom.iframe_host(doc))
                .collect::<Vec<_>>()
        };
        for host in hosts {
            let Some(rect) = self
                .content_rect(host)
                .and_then(|r| visible.intersection(&image_prefetch_area(r)))
            else {
                return false;
            };
            visible = rect;
        }
        true
    }

    #[cfg(all(windows, feature = "gpu"))]
    pub fn set_dxgi_canvas_hooks(
        &self,
        writer: crate::DxgiCanvasWriter,
        remover: crate::DirectGpuSurfaceRemover,
    ) {
        self.state
            .borrow_mut()
            .canvas
            .gpu
            .set_dxgi_hooks(writer, remover);
    }

    /// 导入失败可能发生在最后一次绘制之后。即使没有新的 JS 绘制也要恢复画面。
    #[cfg(feature = "gpu")]
    pub fn fallback_gpu_canvas(&self, node: NodeId) {
        if self.state.borrow_mut().canvas.gpu.fallback(node) {
            let state = self.state.borrow();
            if state.dom.exists(node) {
                let mut view = self.view.borrow_mut();
                view.changed.insert(node);
                view.partitions.insert(state.dom.partition_of(node));
            }
        }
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

    /// 冷恢复时按需读取仍在文档里的图源。不复制 URL、画布或整张图片表。
    /// 迭代时文档处于只读借用，回调不得进入脚本。
    pub fn with_image_sources(
        &self,
        visit: impl FnOnce(&mut dyn Iterator<Item = crate::canvas::ImageBytes>),
    ) {
        let state = self.state.borrow();
        visit(&mut state.images.loaded().map(|(_, image)| image));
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
        let t0 = crate::img_trace::enabled().then(web_time::Instant::now);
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

/// 提前一屏发起请求，为滚动预留传输和解码时间。
fn image_prefetch_area(view: Rect) -> Rect {
    Rect::new(
        view.x - view.width,
        view.y - view.height,
        3. * view.width,
        3. * view.height,
    )
}

fn push_picture_imgs(dom: &crate::dom::Dom, picture: crate::NodeId, out: &mut Vec<crate::NodeId>) {
    for &child in dom.children(picture) {
        if dom.get(child).and_then(|n| n.tag()) == Some("img") {
            out.push(child);
        }
    }
}

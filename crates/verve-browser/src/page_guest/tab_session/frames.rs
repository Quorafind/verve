//! 宿主权威 `FrameTree`：管理跨源 `<iframe>` (OOPIF) 子进程生命周期、安全策略、
//! 跨进程 `postMessage` 路由、零拷贝瓦片合成、输入/焦点/IME 派发与子帧崩溃隔离。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use url::Url;
use verve::origin::OriginValue;
use verve_dom::{
    FrameToken, NodeId, Rect, RemoteFrameContext, RemoteFrameRequest, RemoteFrameSource,
    RemoteFrameTarget, SandboxFlags,
};
use verve_layout::{BoxItem, DisplayList, ImageTable, PaintItem, PaintItems, TextMeasurer};
use verve_page::{PageInput, PageView, PointerKind};

use super::super::job::Job;
use super::super::process::{
    FRAME_SLOT_STRIDE, FrameToHost, HostToFrame, ProjectedOverlay, RendererProcess, Settings,
    SubframeConfig,
};
use super::super::{PageConfig, TabEvent};
use super::{Load, Opening, opening};
use crate::cookies::BrowserCookies;
use crate::net::renderer::security::FrameSecurityContext;

/// 单标签页允许同时存活的跨进程 OOPIF 上限，防止恶意页面通过大量跨源 iframe 耗尽进程/内存。
pub(super) const MAX_OOPIFS_PER_TAB: usize = 32;
/// 跨进程 frame 嵌套深度上限（与 HTML / `verve-dom` 的 `DEEPEST = 16` 一致）。
pub(super) const MAX_FRAME_DEPTH: u8 = 16;

// 与 `frame.rs::NEXT_REVISION` 保持同方向高位空间，使 `is_projected_frame` 持续成立。
static COMPOSITE_REVISION: AtomicU64 = AtomicU64::new(u64::MAX - (1 << 20));

/// 生成新 OOPIF 进程时所需的宿主只读上下文。
pub(super) struct SpawnContext<'a> {
    pub settings: &'static Settings,
    pub tab_id: u64,
    pub window_id: u64,
    pub root_url: &'a str,
    pub generation: u64,
    pub scale: f32,
    pub zoom: u16,
    pub dark: bool,
    pub visible: bool,
    pub remote_fonts: bool,
    pub reduce_motion: bool,
    pub start_color: crate::workspace::SpaceColor,
    pub measurer: &'a Arc<dyn TextMeasurer>,
    pub cookies: &'a BrowserCookies,
    pub wake: &'a verve::Waker,
    #[cfg(feature = "devtools")]
    pub console: &'a std::sync::Weak<crate::diag::LocalConsole>,
}

/// 每轮 `FrameTree::poll_all` 向上冒泡给 `TabSession` 的汇总结果。
#[derive(Default)]
pub(super) struct FramePollResult {
    pub composite_dirty: bool,
    pub events: Vec<(FrameToken, TabEvent)>,
    pub dialogs: Vec<(FrameToken, u64, verve_dom::DialogRequest)>,
    pub top_nav: Option<(String, bool)>,
}

/// `PageView` 中可零拷贝复用的渲染投影状态（不含一次性 `Update`）。
#[derive(Clone)]
struct CachedView {
    applied: u64,
    wants_frame: bool,
    gliding: Vec<NodeId>,
    ime_rect: Option<Rect>,
    drop_effect: Option<verve_dom::DropEffect>,
    display_list: Option<Arc<DisplayList>>,
    images: Arc<ImageTable>,
    videos: Arc<verve_page::VideoFrameTable>,
    open_select: Option<NodeId>,
}

impl CachedView {
    fn refresh(slot: &mut Option<Self>, view: &PageView) {
        let mut next = Self::from_view(view);
        if view.update.is_none() && view.ime_rect.is_none() {
            next.ime_rect = slot.as_ref().and_then(|old| old.ime_rect);
        }
        *slot = Some(next);
    }

    fn from_view(view: &PageView) -> Self {
        Self {
            applied: view.applied,
            wants_frame: view.wants_frame,
            gliding: view.gliding.clone(),
            ime_rect: view.ime_rect,
            drop_effect: view.drop_effect,
            display_list: view.display_list.clone(),
            images: Arc::clone(&view.images),
            videos: Arc::clone(&view.videos),
            open_select: view.open_select,
        }
    }

    fn into_view(self, update: Option<verve_dom::Update>) -> PageView {
        PageView {
            applied: self.applied,
            update,
            wants_frame: self.wants_frame,
            gliding: self.gliding,
            ime_rect: self.ime_rect,
            drop_effect: self.drop_effect,
            display_list: self.display_list,
            images: self.images,
            videos: self.videos,
            open_select: self.open_select,
        }
    }
}

struct RemoteFrameNode {
    token: FrameToken,
    parent: FrameToken,
    owner_node: NodeId,
    depth: u8,
    slot_index: u32,
    url: String,
    sandbox: SandboxFlags,
    name: String,
    geometry: Option<ProjectedOverlay>,
    last_viewport: Option<(u32, u32, f32)>,
    // 尺寸相同的子帧也可能刚刚重新滚入视口。
    visible: bool,
    keep_alive: bool,
    process: Option<RendererProcess>,
    crashed: bool,
    view: Option<CachedView>,
    pending_redirect: Arc<Mutex<Option<Url>>>,
    child_geometries: Vec<ProjectedOverlay>,
}

/// 单标签页内所有跨进程 OOPIF 的宿主权威管理树（根文档固定为 `FrameToken = 0`）。
#[derive(Default)]
pub(super) struct FrameTree {
    next_token: u64,
    /// `slot_index` 位图（bit `i` 表示槽位 `i + 1` 是否在用，范围 `1..=MAX_OOPIFS_PER_TAB`）。
    used_slots: u64,
    frames: HashMap<FrameToken, RemoteFrameNode>,
    /// 按创建顺序轮询进程。绘制与命中顺序取自各父文档的投影。
    order: Vec<FrameToken>,
    /// 根文档最新上报的子 OOPIF 几何列表（窗口坐标）。
    root_geometries: Vec<ProjectedOverlay>,
    /// 根文档最近一帧的投影视图缓存（任一 OOPIF 刷新时即使父页静止也能重新合成）。
    root_view: Option<CachedView>,
    root_snapshot: Option<verve_dom::Snapshot>,
    // 几何不变时保持图层段的标识，换帧只需刷新像素。
    layers: [Arc<[PaintItem]>; 2],
    root_caret: Option<Rect>,
    presented_caret: Option<Rect>,
    /// 当前键盘/IME/剪贴板焦点所在子帧（`None` 表示焦点在主文档）。
    focused_frame: Option<FrameToken>,
    /// 宿主当前可见性（用于子帧初始化与显隐同步）。
    visible: bool,
}

impl FrameTree {
    pub(super) fn is_live(&self, token: FrameToken) -> bool {
        self.frames.get(&token).is_some_and(|n| n.process.is_some())
    }

    pub(super) fn keep_alive(&self) -> bool {
        self.frames.values().any(|node| node.keep_alive)
    }

    pub(super) fn clear(&mut self) {
        self.frames.clear();
        self.order.clear();
        self.used_slots = 0;
        self.root_geometries.clear();
        self.root_view = None;
        self.root_snapshot = None;
        self.layers = Default::default();
        self.root_caret = None;
        self.presented_caret = None;
        self.focused_frame = None;
    }

    pub(super) fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        for node in self.frames.values_mut() {
            node.sync_visibility(visible);
        }
    }

    pub(super) fn set_zoom(&mut self, factor: f32) {
        for node in self.frames.values() {
            if let Some(process) = &node.process {
                let _ = process.submit(Job::Zoom(factor), None);
            }
        }
    }

    pub(super) fn answer_dialog(
        &self,
        frame: FrameToken,
        ticket: u64,
        answer: verve_dom::DialogAnswer,
    ) {
        if let Some(node) = self.frames.get(&frame)
            && let Some(process) = &node.process
        {
            process.answer_dialog(ticket, answer);
        }
    }

    pub(super) fn update_geometries(
        &mut self,
        parent: FrameToken,
        overlays: Vec<ProjectedOverlay>,
        scale: f32,
        tab_visible: bool,
    ) -> bool {
        self.visible = tab_visible;
        if parent == 0 {
            self.root_geometries = overlays;
        } else if let Some(node) = self.frames.get_mut(&parent) {
            node.child_geometries = overlays;
        } else {
            return false;
        }
        self.sync_child_geometries(parent, scale)
    }

    fn sync_child_geometries(&mut self, parent: FrameToken, scale: f32) -> bool {
        // 祖先滚出视口时清掉所有后代的投影，保留其局部几何以供重新显示。
        let (parent_origin, parent_clip, raw_list) =
            self.parent_geometry_frame(parent).unwrap_or_default();
        let parent_visible = self.visible;
        let mut changed = false;
        let child_tokens: Vec<FrameToken> = self
            .order
            .iter()
            .copied()
            .filter(|t| self.frames.get(t).is_some_and(|n| n.parent == parent))
            .collect();
        for token in child_tokens {
            let Some(node) = self.frames.get_mut(&token) else {
                continue;
            };
            let matched = raw_list
                .iter()
                .find(|o| o.node == node.owner_node)
                .copied()
                .map(|o| offset_overlay(o, parent_origin, parent_clip))
                .filter(|o| o.visible.width > 0. && o.visible.height > 0.);
            if node.geometry != matched {
                node.geometry = matched;
                changed = true;
            }
            sync_node_viewport(node, scale, parent_visible);
            if !node.child_geometries.is_empty() || matched.is_none() {
                changed |= self.sync_child_geometries(token, scale);
            }
        }
        changed
    }

    fn parent_geometry_frame(
        &self,
        parent: FrameToken,
    ) -> Option<([f32; 2], Option<Rect>, Vec<ProjectedOverlay>)> {
        if parent == 0 {
            return Some(([0., 0.], None, self.root_geometries.clone()));
        }
        let node = self.frames.get(&parent)?;
        let g = node.geometry?;
        let clip = g
            .clip
            .and_then(|c| g.visible.intersection(&c))
            .unwrap_or(g.visible);
        Some((
            [g.bounds.x, g.bounds.y],
            Some(clip),
            node.child_geometries.clone(),
        ))
    }

    pub(super) fn handle_frame_events(
        &mut self,
        sender: FrameToken,
        events: Vec<FrameToHost>,
        ctx: &SpawnContext<'_>,
        root_send: &dyn Fn(HostToFrame),
        top_nav: &mut Option<(String, bool)>,
    ) -> bool {
        let mut dirty = false;
        for event in events {
            match event {
                FrameToHost::NavigateChild(req) => {
                    if self.navigate_child(sender, req, Opening::default(), ctx) {
                        dirty = true;
                    }
                }
                FrameToHost::RemoveChild { owner_node } => {
                    if self.remove_child_by_owner(sender, owner_node) {
                        dirty = true;
                    }
                }
                FrameToHost::PostMessage {
                    target,
                    target_origin,
                    payload,
                } => {
                    self.route_post_message(
                        sender,
                        target,
                        target_origin,
                        payload,
                        ctx.root_url,
                        root_send,
                    );
                }
                FrameToHost::NavigateTop {
                    url,
                    user_activated,
                } => {
                    if self.authorize_top_navigation(sender, &url, user_activated) {
                        *top_nav = Some((url, user_activated));
                    }
                }
            }
        }
        dirty
    }

    fn validate_child_navigation(
        &self,
        parent: FrameToken,
        req: &RemoteFrameRequest,
        root_url: &str,
    ) -> Option<(u8, SandboxFlags, Vec<Option<Url>>)> {
        let parsed = Url::parse(&req.url).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        let parent_depth = if parent == 0 {
            0
        } else {
            self.frames.get(&parent)?.depth
        };
        let depth = parent_depth.saturating_add(1);
        if depth > MAX_FRAME_DEPTH {
            return None;
        }
        // 防循环嵌套：对比宿主权威祖先 URL 链（忽略 fragment）。
        let ancestor_urls = self.ancestor_urls(parent, root_url);
        let mut norm_target = parsed;
        norm_target.set_fragment(None);
        if ancestor_urls.iter().any(|u| {
            Url::parse(u).ok().is_some_and(|mut anc| {
                anc.set_fragment(None);
                anc == norm_target
            })
        }) {
            return None;
        }
        // 单调收紧 sandbox：宿主绝不信任子进程试图放宽的权限。
        let parent_sandbox = if parent == 0 {
            SandboxFlags::NONE
        } else {
            self.frames
                .get(&parent)
                .map_or(SandboxFlags::STRICT, |p| p.sandbox)
        };
        Some((
            depth,
            parent_sandbox.restrict(req.sandbox),
            self.ancestor_origins(parent, root_url),
        ))
    }

    fn navigate_child(
        &mut self,
        parent: FrameToken,
        req: RemoteFrameRequest,
        opening: Opening,
        ctx: &SpawnContext<'_>,
    ) -> bool {
        let Some((depth, effective_sandbox, ancestor_origins)) =
            self.validate_child_navigation(parent, &req, ctx.root_url)
        else {
            return false;
        };
        // 若该 `(parent, owner_node)` 已挂载旧 OOPIF，先拆除旧进程及全部后代，复用几何与槽位。
        let existing_geom = self
            .find_child(parent, req.owner_node)
            .and_then(|t| self.frames.get(&t).and_then(|n| n.geometry));
        let _ = self.remove_child_by_owner(parent, req.owner_node);

        if self.frames.len() >= MAX_OOPIFS_PER_TAB {
            return false;
        }
        let Some(slot_index) = self.alloc_slot() else {
            return false;
        };
        self.next_token += 1;
        let token = self.next_token;

        let geometry =
            existing_geom.or_else(|| self.lookup_initial_geometry(parent, req.owner_node));
        let viewport = geometry
            .map(|g| (g.bounds.width.max(1.), g.bounds.height.max(1.)))
            .unwrap_or((300., 150.));
        let pending_redirect = Arc::new(Mutex::new(None));
        let process = spawn_oopif_process(
            ctx,
            token,
            parent,
            slot_index,
            &req.url,
            opening,
            &req.name,
            effective_sandbox,
            ancestor_origins,
            viewport,
            ctx.visible && geometry.is_some(),
            Arc::clone(&pending_redirect),
        );
        self.frames.insert(
            token,
            RemoteFrameNode {
                token,
                parent,
                owner_node: req.owner_node,
                depth,
                slot_index,
                url: req.url,
                sandbox: effective_sandbox,
                name: req.name,
                geometry,
                last_viewport: geometry.map(|g| {
                    (
                        g.bounds.width.round().max(1.) as u32,
                        g.bounds.height.round().max(1.) as u32,
                        ctx.scale,
                    )
                }),
                visible: ctx.visible && geometry.is_some(),
                keep_alive: false,
                process: Some(process),
                crashed: false,
                view: None,
                pending_redirect,
                child_geometries: Vec::new(),
            },
        );
        self.order.push(token);
        true
    }

    fn remove_child_by_owner(&mut self, parent: FrameToken, owner_node: NodeId) -> bool {
        let Some(token) = self.find_child(parent, owner_node) else {
            return false;
        };
        self.remove_subtree(token);
        true
    }

    fn remove_subtree(&mut self, root: FrameToken) {
        let mut stack = vec![root];
        let mut gone = Vec::new();
        while let Some(tok) = stack.pop() {
            gone.push(tok);
            for (&child_tok, node) in &self.frames {
                if node.parent == tok {
                    stack.push(child_tok);
                }
            }
        }
        for tok in gone {
            if self.focused_frame == Some(tok) {
                self.focused_frame = None;
            }
            if let Some(node) = self.frames.remove(&tok) {
                self.free_slot(node.slot_index);
            }
            self.order.retain(|&t| t != tok);
        }
    }

    fn mark_crashed(&mut self, token: FrameToken) {
        let Some(node) = self.frames.get_mut(&token) else {
            return;
        };
        node.process = None;
        node.view = None;
        node.crashed = true;
        node.keep_alive = false;
        node.child_geometries.clear();
        if self.focused_frame == Some(token) {
            self.focused_frame = None;
        }
        // 保留这个节点的占位块，断开它的整棵子树，包括仍在运行的孙进程。
        let children: Vec<_> = self
            .frames
            .values()
            .filter(|n| n.parent == token)
            .map(|n| n.token)
            .collect();
        for child in children {
            self.remove_subtree(child);
        }
    }

    fn find_child(&self, parent: FrameToken, owner_node: NodeId) -> Option<FrameToken> {
        self.frames
            .values()
            .find(|n| n.parent == parent && n.owner_node == owner_node)
            .map(|n| n.token)
    }

    fn lookup_initial_geometry(
        &self,
        parent: FrameToken,
        owner_node: NodeId,
    ) -> Option<ProjectedOverlay> {
        if parent == 0 {
            self.root_geometries
                .iter()
                .find(|o| o.node == owner_node)
                .copied()
        } else {
            let p = self.frames.get(&parent)?;
            let pg = p.geometry?;
            let clip = pg
                .clip
                .and_then(|c| pg.visible.intersection(&c))
                .unwrap_or(pg.visible);
            p.child_geometries
                .iter()
                .find(|o| o.node == owner_node)
                .copied()
                .map(|o| offset_overlay(o, [pg.bounds.x, pg.bounds.y], Some(clip)))
        }
    }

    fn route_post_message(
        &self,
        sender: FrameToken,
        target: RemoteFrameTarget,
        target_origin: Option<String>,
        payload: Vec<u8>,
        root_url: &str,
        root_send: &dyn Fn(HostToFrame),
    ) {
        let source_origin = self.authoritative_origin(sender, root_url);
        match target {
            RemoteFrameTarget::Child(owner_node) => {
                let Some(child_tok) = self.find_child(sender, owner_node) else {
                    return;
                };
                if let Some(child) = self.frames.get(&child_tok)
                    && let Some(process) = &child.process
                {
                    process.send_frame_command(HostToFrame::DeliverMessage {
                        source: RemoteFrameSource::Frame(sender),
                        source_origin,
                        target_origin,
                        payload,
                    });
                }
            }
            RemoteFrameTarget::Frame(target_token) => {
                // 校验目标属于同一 FrameTree 内的合法祖先关系（禁止任意猜测或越界寻址）。
                if !self.is_ancestor(sender, target_token) {
                    return;
                }
                let sender_node = self.frames.get(&sender);
                let source = match sender_node {
                    Some(n) if n.parent == target_token => RemoteFrameSource::Child(n.owner_node),
                    _ => RemoteFrameSource::Frame(sender),
                };
                let cmd = HostToFrame::DeliverMessage {
                    source,
                    source_origin,
                    target_origin,
                    payload,
                };
                if target_token == 0 {
                    root_send(cmd);
                } else if let Some(target_node) = self.frames.get(&target_token)
                    && let Some(process) = &target_node.process
                {
                    process.send_frame_command(cmd);
                }
            }
        }
    }

    fn authorize_top_navigation(
        &self,
        sender: FrameToken,
        url: &str,
        user_activated: bool,
    ) -> bool {
        if sender == 0 {
            return false;
        }
        let Some(node) = self.frames.get(&sender) else {
            return false;
        };
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return false;
        }
        if node.sandbox.is_active() {
            node.sandbox.allows_top_navigation(user_activated)
        } else {
            user_activated
        }
    }

    fn is_ancestor(&self, mut frame: FrameToken, candidate: FrameToken) -> bool {
        if frame == 0 {
            return false;
        }
        for _ in 0..=MAX_FRAME_DEPTH {
            let Some(node) = self.frames.get(&frame) else {
                return false;
            };
            if node.parent == candidate {
                return true;
            }
            if node.parent == 0 {
                return false;
            }
            frame = node.parent;
        }
        false
    }

    fn authoritative_origin(&self, frame: FrameToken, root_url: &str) -> String {
        if frame == 0 {
            return Url::parse(root_url)
                .ok()
                .map(|u| OriginValue::from_url(&u).serialize())
                .unwrap_or_else(|| "null".to_owned());
        }
        let Some(node) = self.frames.get(&frame) else {
            return "null".to_owned();
        };
        if !node.sandbox.allows_same_origin() {
            return "null".to_owned();
        }
        Url::parse(&node.url)
            .ok()
            .map(|u| OriginValue::from_url(&u).serialize())
            .unwrap_or_else(|| "null".to_owned())
    }

    fn ancestor_urls(&self, mut current: FrameToken, root_url: &str) -> Vec<String> {
        let mut out = Vec::new();
        for _ in 0..=MAX_FRAME_DEPTH {
            if current == 0 {
                out.push(root_url.to_owned());
                break;
            }
            let Some(node) = self.frames.get(&current) else {
                break;
            };
            out.push(node.url.clone());
            current = node.parent;
        }
        out
    }

    fn ancestor_origins(&self, mut current: FrameToken, root_url: &str) -> Vec<Option<Url>> {
        let mut out = Vec::new();
        for _ in 0..=MAX_FRAME_DEPTH {
            if current == 0 {
                let origin = Url::parse(root_url)
                    .ok()
                    .filter(|u| !OriginValue::from_url(u).is_opaque());
                out.push(origin);
                break;
            }
            let Some(node) = self.frames.get(&current) else {
                break;
            };
            let origin = if node.sandbox.allows_same_origin() {
                Url::parse(&node.url)
                    .ok()
                    .filter(|u| !OriginValue::from_url(u).is_opaque())
            } else {
                None
            };
            out.push(origin);
            current = node.parent;
        }
        out
    }

    /// 轮询全部存活 OOPIF 进程，处理跨源重定向进程切换、子帧崩溃隔离、嵌套事件与帧更新。
    pub(super) fn poll_all(
        &mut self,
        ctx: &SpawnContext<'_>,
        root_send: &dyn Fn(HostToFrame),
    ) -> FramePollResult {
        let mut result = FramePollResult::default();
        if self.order.is_empty() {
            return result;
        }
        let tokens = self.order.clone();
        let mut batch = PollBatch::default();
        for token in tokens {
            self.poll_one_frame(token, &mut result, &mut batch);
        }
        self.finish_poll_batch(batch, ctx, root_send, &mut result);
        result.events.retain(|(token, _)| self.is_live(*token));
        result.dialogs.retain(|(token, _, _)| self.is_live(*token));
        result
    }

    fn poll_one_frame(
        &mut self,
        token: FrameToken,
        result: &mut FramePollResult,
        batch: &mut PollBatch,
    ) {
        let Some(node) = self.frames.get_mut(&token) else {
            return;
        };
        if node.crashed {
            return;
        }
        if let Some(redirect) = node
            .pending_redirect
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            batch
                .swap_requests
                .push((token, redirect.into(), Opening::default()));
            return;
        }
        let Some(process) = &mut node.process else {
            return;
        };
        let Some(polled) = process.poll() else {
            // 子帧进程崩溃/OOM 仅影响该 iframe，绝不拖垮父标签页！
            self.mark_crashed(token);
            result.composite_dirty = true;
            return;
        };
        if let Some(frame) = polled.frame {
            CachedView::refresh(&mut node.view, &frame);
            result.composite_dirty = true;
        }
        if let Some(rf) = polled.remote_frames {
            batch.geom_updates.push((token, rf));
        }
        if !polled.frame_events.is_empty() {
            batch.child_events.push((token, polled.frame_events));
        }
        if let Some((ticket, req)) = polled.dialog {
            result.dialogs.push((token, ticket, req));
        }
        collect_events(node, polled.events, self.focused_frame, result, batch);
    }

    fn finish_poll_batch(
        &mut self,
        batch: PollBatch,
        ctx: &SpawnContext<'_>,
        root_send: &dyn Fn(HostToFrame),
        result: &mut FramePollResult,
    ) {
        // 重定向、子帧内导航和刷新都仅替换该帧及其后代。
        for (token, target, opening) in batch.swap_requests {
            if let Some(node) = self.frames.get(&token) {
                let req = RemoteFrameRequest {
                    owner_node: node.owner_node,
                    url: target,
                    sandbox: node.sandbox,
                    name: node.name.clone(),
                    referrer_policy: None,
                    referrer: None,
                    user_activated: false,
                };
                let parent = node.parent;
                if self.navigate_child(parent, req, opening, ctx) {
                    result.composite_dirty = true;
                }
            }
        }
        for (parent_tok, overlays) in batch.geom_updates {
            result.composite_dirty |=
                self.update_geometries(parent_tok, overlays, ctx.scale, self.visible);
        }
        for (sender_tok, events) in batch.child_events {
            if self.is_live(sender_tok) {
                result.composite_dirty |= self.handle_frame_events(
                    sender_tok,
                    events,
                    ctx,
                    root_send,
                    &mut result.top_nav,
                );
            }
        }
        for token in batch.load_notifications {
            let Some(node) = self.frames.get(&token) else {
                continue;
            };
            let cmd = HostToFrame::MarkLoaded {
                owner_node: node.owner_node,
            };
            if node.parent == 0 {
                root_send(cmd);
            } else if let Some(process) = self
                .frames
                .get(&node.parent)
                .and_then(|n| n.process.as_ref())
            {
                process.send_frame_command(cmd);
            }
        }
    }

    /// 将主文档与全部可见 OOPIF 的投影瓦片合并为单一 `PageView`（零像素拷贝）。
    pub(super) fn compose(&mut self, fresh_root: Option<PageView>) -> Option<PageView> {
        if let Some(view) = &fresh_root {
            if let Some(update) = &view.update {
                self.root_snapshot = Some(update.snapshot.clone());
                self.root_caret = view.ime_rect;
            }
            if !self.frames.is_empty() {
                self.root_view = Some(CachedView::from_view(view));
            }
        }
        let mut base = fresh_root.or_else(|| Some(self.root_view.clone()?.into_view(None)))?;
        let caret = if self.focused_frame.is_some() {
            self.focused_ime_rect()
        } else {
            self.root_caret
        };
        // 普通 ACK 不改变输入法状态。只有子帧移动光标或失焦时，才重发共享的
        // 宿主快照，让两个前端都能在根文档静止时更新或清除候选框。
        if base.update.is_none() && self.presented_caret != caret {
            base.update = self
                .root_snapshot
                .clone()
                .map(|snapshot| verve_dom::Update {
                    snapshot,
                    changes: Default::default(),
                });
        }
        self.presented_caret = caret;
        base.ime_rect = caret;
        if self.frames.is_empty() {
            if self.root_view.take().is_some() {
                self.layers = Default::default();
            }
            return Some(base);
        }
        let Some(root_list) = base.display_list.as_deref() else {
            return Some(base);
        };
        let merged_images = self.merge_frame_images(&base);
        let composed_list = self.build_composed_display_list(root_list);
        base.wants_frame |= self
            .frames
            .values()
            .any(|n| n.visible && n.view.as_ref().is_some_and(|v| v.wants_frame));
        base.display_list = Some(composed_list);
        base.images = merged_images;
        Some(base)
    }

    fn merge_frame_images(&self, base: &PageView) -> Arc<ImageTable> {
        let mut tables: Vec<&ImageTable> = vec![base.images.as_ref()];
        for &tok in &self.order {
            if let Some(node) = self.frames.get(&tok)
                && node.geometry.is_some()
                && let Some(view) = &node.view
            {
                tables.push(view.images.as_ref());
            }
        }
        Arc::new(ImageTable::merge_tiles(tables))
    }

    fn children_in_paint_order(
        &self,
        parent: FrameToken,
    ) -> Vec<(&RemoteFrameNode, ProjectedOverlay)> {
        let order = if parent == 0 {
            &self.root_geometries
        } else {
            &self.frames[&parent].child_geometries
        };
        let mut children: Vec<_> = self
            .frames
            .values()
            .filter(|n| n.parent == parent)
            .filter_map(|n| Some((n, n.geometry?)))
            .collect();
        children.sort_unstable_by_key(|(n, _)| {
            (order.iter().position(|g| g.node == n.owner_node), n.token)
        });
        children
    }

    fn build_composed_display_list(&mut self, root_list: &DisplayList) -> Arc<DisplayList> {
        let mut layers = [Vec::new(), Vec::new()];
        for (node, geom) in self.children_in_paint_order(0) {
            append_frame_visuals(self, &mut layers[usize::from(!geom.underlay)], node, geom);
        }
        // 根文档预测滚动时，拼入的上下两层必须跟随同一个滚动容器。
        let scroll = root_list.items.segments().first().and_then(|items| {
            match (items.first(), items.last()) {
                (Some(PaintItem::PushScroll { node }), Some(PaintItem::PopScroll))
                    if Some(*node) == root_list.root =>
                {
                    Some(*node)
                }
                _ => None,
            }
        });
        for (cached, mut items) in self.layers.iter_mut().zip(layers) {
            if let Some(node) = scroll
                && !items.is_empty()
            {
                items.insert(0, PaintItem::PushScroll { node });
                items.push(PaintItem::PopScroll);
            }
            if cached.as_ref() != items.as_slice() {
                *cached = items.into();
            }
        }
        let [underlays, overlays] = &self.layers;
        let root_segs = root_list.items.segments();
        let mut segments = Vec::with_capacity(root_segs.len() + 2);
        if !underlays.is_empty() {
            segments.push(Arc::clone(underlays));
        }
        if let Some(root_visuals) = root_segs.first() {
            segments.push(Arc::clone(root_visuals));
        }
        if !overlays.is_empty() {
            segments.push(Arc::clone(overlays));
        }
        segments.extend(root_segs.iter().skip(1).cloned());
        Arc::new(DisplayList {
            revision: COMPOSITE_REVISION.fetch_sub(1, Ordering::Relaxed),
            items: PaintItems::from_segments(segments),
            root: root_list.root,
            scrolls: root_list.scrolls.clone(),
            baked_scrolls: root_list.baked_scrolls.clone(),
            sticky_scrolls: root_list.sticky_scrolls.clone(),
            ..Default::default()
        })
    }

    fn focused_ime_rect(&self) -> Option<Rect> {
        let node = self.frames.get(&self.focused_frame?)?;
        let geom = node.geometry?;
        let rect = node.view.as_ref()?.ime_rect?;
        Some(Rect::new(
            rect.x + geom.bounds.x,
            rect.y + geom.bounds.y,
            rect.width,
            rect.height,
        ))
    }

    /// 根文档固定使用 0，子帧编号在同一棵树内不复用。
    pub(super) fn keyboard_frame(&self) -> FrameToken {
        self.focused_frame.unwrap_or(0)
    }

    pub(super) fn send_input(&self, token: FrameToken, input: PageInput) -> u64 {
        self.frames
            .get(&token)
            .and_then(|node| node.process.as_ref())
            .map_or(0, |process| process.submit(Job::Input(input), None))
    }

    pub(super) fn route_input(&mut self, mut input: PageInput) -> (FrameToken, PageInput) {
        if self.frames.is_empty() {
            return (0, input);
        }
        let down = matches!(
            input,
            PageInput::Pointer {
                kind: PointerKind::Down,
                ..
            }
        );
        let token = match &mut input {
            PageInput::Pointer {
                pointer, target, ..
            }
            | PageInput::Wheel {
                pointer, target, ..
            } => {
                let hit = self.hit_test_oopif(pointer.x, pointer.y);
                if down {
                    self.set_focus(hit.map(|(tok, _)| tok));
                }
                if let Some((tok, origin)) = hit {
                    pointer.x -= origin[0];
                    pointer.y -= origin[1];
                    *target = None;
                    tok
                } else {
                    0
                }
            }
            PageInput::Key { .. } | PageInput::Text(_) | PageInput::Composition(_) => {
                self.keyboard_frame()
            }
            PageInput::Focus(active) => {
                if let Some(token) = self.focused_frame {
                    self.send_input(token, PageInput::Focus(*active));
                }
                0
            }
            PageInput::ColorScheme { dark } => {
                self.broadcast_to_frames(false, || PageInput::ColorScheme { dark: *dark });
                0
            }
            PageInput::Frame { now } => {
                self.broadcast_to_frames(true, || PageInput::Frame { now: *now });
                0
            }
            _ => 0,
        };
        (token, input)
    }

    fn broadcast_to_frames(&self, visible_only: bool, make: impl Fn() -> PageInput) {
        for node in self.frames.values() {
            if (!visible_only || node.visible)
                && let Some(process) = &node.process
            {
                let _ = process.submit(Job::Input(make()), None);
            }
        }
    }

    fn set_focus(&mut self, next: Option<FrameToken>) {
        if self.focused_frame == next {
            return;
        }
        if let Some(old) = self.focused_frame
            && let Some(node) = self.frames.get(&old)
            && let Some(process) = &node.process
        {
            let _ = process.submit(Job::Input(PageInput::Focus(false)), None);
        }
        self.focused_frame = next;
        if let Some(new_tok) = next
            && let Some(node) = self.frames.get(&new_tok)
            && let Some(process) = &node.process
        {
            let _ = process.submit(Job::Input(PageInput::Focus(true)), None);
        }
    }

    /// 每层独立命中父文档，避免混用不同进程的节点编号，尊重遮挡与 pointer-events。
    fn hit_test_oopif(&self, x: f32, y: f32) -> Option<(FrameToken, [f32; 2])> {
        let mut parent = 0;
        let mut origin = [0., 0.];
        let mut view = self.root_view.as_ref();
        loop {
            let list = view.and_then(|v| v.display_list.as_deref());
            let hit = list.and_then(|list| list.hit_test(x - origin[0], y - origin[1], &|_| None));
            let child = self
                .children_in_paint_order(parent)
                .into_iter()
                .rev()
                .find(|(node, g)| {
                    let bounds = g.bounds;
                    node.visible
                        && !node.crashed
                        && (list.is_none() || hit == Some(node.owner_node))
                        && g.visible.contains(x, y)
                        && g.clip.is_none_or(|clip| clip.contains(x, y))
                        && verve_webview::plan::viewport_contains(
                            [bounds.width, bounds.height],
                            g.radii,
                            [x - bounds.x, y - bounds.y],
                        )
                });
            let Some((node, geom)) = child else { break };
            parent = node.token;
            origin = [geom.bounds.x, geom.bounds.y];
            if node.child_geometries.is_empty() {
                break;
            }
            view = node.view.as_ref();
        }
        (parent != 0).then_some((parent, origin))
    }

    fn alloc_slot(&mut self) -> Option<u32> {
        for idx in 0..MAX_OOPIFS_PER_TAB {
            let bit = 1u64 << idx;
            if (self.used_slots & bit) == 0 {
                self.used_slots |= bit;
                return Some((idx + 1) as u32);
            }
        }
        None
    }

    fn free_slot(&mut self, slot_index: u32) {
        if let Some(idx) = slot_index.checked_sub(1)
            && (idx as usize) < MAX_OOPIFS_PER_TAB
        {
            self.used_slots &= !(1u64 << idx);
        }
    }
}

#[derive(Default)]
struct PollBatch {
    child_events: Vec<(FrameToken, Vec<FrameToHost>)>,
    geom_updates: Vec<(FrameToken, Vec<ProjectedOverlay>)>,
    load_notifications: Vec<FrameToken>,
    swap_requests: Vec<(FrameToken, String, Opening)>,
}

fn collect_events(
    node: &mut RemoteFrameNode,
    events: Vec<TabEvent>,
    focused: Option<FrameToken>,
    result: &mut FramePollResult,
    batch: &mut PollBatch,
) {
    let token = node.token;
    let mut navigation = None;
    let mut reload = None;
    for event in events {
        match event {
            TabEvent::Committed { url } | TabEvent::InPageUrl { url } => node.url = url,
            TabEvent::LoadFinished => batch.load_notifications.push(token),
            TabEvent::KeepAlive(on) => node.keep_alive = on,
            TabEvent::NavigateRequest { url, opening, .. } => {
                if let Some(mut opening) = opening.reported() {
                    opening.window_handle = None;
                    navigation = Some((url, opening));
                }
            }
            TabEvent::ReloadRequest { source } => reload = Some(opening::reported(source)),
            TabEvent::ContextMenu(mut params) => {
                if let Some(g) = node.geometry {
                    params.x += g.bounds.x;
                    params.y += g.bounds.y;
                    result.events.push((token, TabEvent::ContextMenu(params)));
                }
            }
            TabEvent::OpenTab { .. }
            | TabEvent::Peek { .. }
            | TabEvent::ReadClipboard { .. }
            | TabEvent::WriteClipboard(_)
            | TabEvent::FormProblem(_) => result.events.push((token, event)),
            TabEvent::ChooseFiles(_) if node.visible && focused == Some(token) => {
                result.events.push((token, event));
            }
            TabEvent::Download(mut download) => {
                // 子帧导航转为下载时不能回滚主文档的历史记录。
                download.navigation = false;
                result.events.push((token, TabEvent::Download(download)));
            }
            _ => {}
        }
    }
    if let Some((url, opening)) =
        navigation.or_else(|| reload.map(|source| (node.url.clone(), source.into())))
    {
        batch.swap_requests.push((token, url, opening));
    }
}

impl RemoteFrameNode {
    fn sync_visibility(&mut self, parent_visible: bool) {
        let visible = parent_visible && self.geometry.is_some();
        if self.visible != visible {
            self.visible = visible;
            if let Some(process) = &self.process {
                process.submit(Job::Visibility { visible, epoch: 0 }, None);
            }
        }
    }
}

fn sync_node_viewport(node: &mut RemoteFrameNode, scale: f32, parent_visible: bool) {
    if let Some(geom) = node.geometry {
        let w = geom.bounds.width.round().max(1.) as u32;
        let h = geom.bounds.height.round().max(1.) as u32;
        let next_vp = Some((w, h, scale));
        if node.last_viewport != next_vp {
            node.last_viewport = next_vp;
            if let Some(process) = &node.process {
                let _ = process.submit(
                    Job::Input(PageInput::Viewport {
                        width: w as f32,
                        height: h as f32,
                        scale,
                    }),
                    None,
                );
            }
        }
    }
    node.sync_visibility(parent_visible);
}

#[allow(clippy::too_many_arguments)]
fn spawn_oopif_process(
    ctx: &SpawnContext<'_>,
    token: FrameToken,
    parent: FrameToken,
    slot_index: u32,
    url: &str,
    opening: Opening,
    name: &str,
    sandbox: SandboxFlags,
    ancestor_origins: Vec<Option<Url>>,
    viewport: (f32, f32),
    visible: bool,
    pending_redirect: Arc<Mutex<Option<Url>>>,
) -> RendererProcess {
    let top_level_site = Url::parse(ctx.root_url)
        .ok()
        .and_then(|u| OriginValue::from_url(&u).site());
    let security = FrameSecurityContext {
        is_subframe: true,
        ancestor_origins,
        sandbox,
        top_level_site,
    };
    let wake_swap = Arc::clone(ctx.wake);
    let on_redirect: Arc<dyn Fn(Url) + Send + Sync> = Arc::new(move |target| {
        *pending_redirect
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(target);
        wake_swap();
    });
    let subframe = SubframeConfig {
        context: RemoteFrameContext {
            frame_id: token,
            parent_frame: parent,
            top_frame: 0,
            name: name.to_owned(),
            sandbox,
        },
        security,
        slot_base: slot_index * FRAME_SLOT_STRIDE,
        on_cross_origin_redirect: Some(on_redirect),
    };
    let config = PageConfig {
        viewport,
        scale: ctx.scale,
        dark: ctx.dark,
        visible,
        measurer: Arc::clone(ctx.measurer),
        cookies: ctx.cookies.clone(),
        remote_fonts: ctx.remote_fonts,
        frame_waker: Some(Arc::clone(ctx.wake)),
        live_videos: None,
    };
    let load = Load {
        tab_id: ctx.tab_id,
        window_id: ctx.window_id,
        opener_window: None,
        url: url.to_owned(),
        opening,
        grant_media: false,
        pinned_links: false,
        shift_click: false,
        reduce_motion: ctx.reduce_motion,
        start_color: ctx.start_color,
        zoom: f32::from(ctx.zoom) / 100.,
    };
    RendererProcess::start_with_subframe(
        ctx.settings,
        ctx.generation.wrapping_mul(64).wrapping_add(token),
        load,
        config,
        Arc::clone(ctx.wake),
        Some(subframe),
        #[cfg(feature = "devtools")]
        ctx.console.clone(),
    )
}

fn offset_overlay(
    o: ProjectedOverlay,
    origin: [f32; 2],
    parent_clip: Option<Rect>,
) -> ProjectedOverlay {
    let shift = |r: Rect| Rect::new(r.x + origin[0], r.y + origin[1], r.width, r.height);
    let bounds = shift(o.bounds);
    let mut visible = shift(o.visible);
    if let Some(pclip) = parent_clip {
        visible = visible
            .intersection(&pclip)
            .unwrap_or(Rect::new(0., 0., 0., 0.));
    }
    let clip = match (o.clip.map(shift), parent_clip) {
        (Some(a), Some(b)) => a.intersection(&b),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    ProjectedOverlay {
        node: o.node,
        bounds,
        visible,
        clip,
        radii: o.radii,
        alpha: o.alpha,
        underlay: o.underlay,
    }
}

fn append_frame_visuals(
    tree: &FrameTree,
    out: &mut Vec<PaintItem>,
    node: &RemoteFrameNode,
    geom: ProjectedOverlay,
) {
    let Some(clip) = geom
        .clip
        .map_or(Some(geom.visible), |c| geom.visible.intersection(&c))
    else {
        return;
    };
    if clip.width <= 0. || clip.height <= 0. {
        return;
    }
    let has_opacity = geom.alpha < 0.999;
    if has_opacity {
        out.push(PaintItem::PushOpacity {
            node: geom.node,
            opacity: geom.alpha,
        });
    }
    let separate_corners = clip != geom.bounds && geom.radii != [0.; 4];
    out.push(PaintItem::PushClip {
        bounds: clip,
        radii: if separate_corners {
            [0.; 4]
        } else {
            geom.radii
        },
    });
    if separate_corners {
        out.push(PaintItem::PushClip {
            bounds: geom.bounds,
            radii: geom.radii,
        });
    }
    if node.crashed {
        // 子帧崩溃占位块：保持父页面完整可用，避免标签页白屏。
        out.push(PaintItem::Box(Box::new(BoxItem::solid(
            0,
            geom.bounds,
            geom.radii,
            [0.945, 0.953, 0.961, 1.0],
        ))));
    } else if let Some(view) = &node.view
        && let Some(list) = view.display_list.as_deref()
        && let Some(visuals) = list.items.segments().first()
    {
        let children = if node.child_geometries.is_empty() {
            Vec::new()
        } else {
            tree.children_in_paint_order(node.token)
        };
        for &(child, g) in &children {
            if g.underlay {
                append_frame_visuals(tree, out, child, g);
            }
        }
        let dx = geom.bounds.x;
        let dy = geom.bounds.y;
        for item in visuals.iter() {
            if let Some(shifted) = translate_paint_item(item, dx, dy) {
                out.push(shifted);
            }
        }
        for (child, g) in children {
            if !g.underlay {
                append_frame_visuals(tree, out, child, g);
            }
        }
    }
    out.push(PaintItem::PopClip);
    if separate_corners {
        out.push(PaintItem::PopClip);
    }
    if has_opacity {
        out.push(PaintItem::PopOpacity);
    }
}

fn translate_paint_item(item: &PaintItem, dx: f32, dy: f32) -> Option<PaintItem> {
    let shift = |r: Rect| Rect::new(r.x + dx, r.y + dy, r.width, r.height);
    match item {
        PaintItem::Box(b) => {
            let mut next = (**b).clone();
            next.bounds = shift(next.bounds);
            Some(PaintItem::Box(Box::new(next)))
        }
        PaintItem::Image {
            node,
            bounds,
            clip,
            image,
            fit,
            frame,
        } => Some(PaintItem::Image {
            node: *node,
            bounds: shift(*bounds),
            clip: shift(*clip),
            image: *image,
            fit: *fit,
            frame: *frame,
        }),
        PaintItem::PushClip { bounds, radii } => Some(PaintItem::PushClip {
            bounds: shift(*bounds),
            radii: *radii,
        }),
        PaintItem::PopClip => Some(PaintItem::PopClip),
        PaintItem::PushOpacity { node, opacity } => Some(PaintItem::PushOpacity {
            node: *node,
            opacity: *opacity,
        }),
        PaintItem::PopOpacity => Some(PaintItem::PopOpacity),
        // 滚动包装由各自子进程烘焙，跨帧合成时不混入父文档滚动容器。
        PaintItem::PushScroll { .. } | PaintItem::PopScroll => None,
        _ => None,
    }
}

#[cfg(test)]
#[path = "frame_regressions.rs"]
mod regressions;

#[cfg(test)]
mod tests {
    use super::*;
    use verve_layout::{ObjectFit, canvas_key};

    pub(super) fn fake_overlay(node: NodeId, bounds: Rect, underlay: bool) -> ProjectedOverlay {
        ProjectedOverlay {
            node,
            bounds,
            visible: bounds,
            clip: None,
            radii: [0.; 4],
            alpha: 1.0,
            underlay,
        }
    }

    #[test]
    fn frame_tree_enforces_sandbox_top_nav_ancestor_origin_and_slot_recycling() {
        let mut tree = FrameTree::default();
        let slot1 = tree.alloc_slot().unwrap();
        let slot2 = tree.alloc_slot().unwrap();
        assert_eq!((slot1, slot2), (1, 2));
        tree.free_slot(slot1);
        assert_eq!(tree.alloc_slot(), Some(1));

        // Insert a sandboxed OOPIF lacking `allow-top-navigation` and `allow-same-origin`.
        let sandbox = SandboxFlags::from_attr("allow-scripts");
        tree.frames.insert(
            1,
            RemoteFrameNode {
                token: 1,
                parent: 0,
                owner_node: 50,
                depth: 1,
                slot_index: 1,
                url: "https://untrusted.example/ad".into(),
                sandbox,
                name: "ad".into(),
                geometry: Some(fake_overlay(50, Rect::new(10., 20., 300., 150.), false)),
                last_viewport: None,
                visible: true,
                keep_alive: false,
                process: None,
                crashed: false,
                view: None,
                pending_redirect: Arc::default(),
                child_geometries: Vec::new(),
            },
        );
        tree.order.push(1);

        // Opaque sandbox forces authoritative origin to "null" and blocks top-level navigation.
        assert_eq!(tree.authoritative_origin(1, "https://app.example/"), "null");
        assert!(!tree.authorize_top_navigation(1, "https://phish.example/", true));
        assert!(!tree.authorize_top_navigation(1, "javascript:alert(1)", true));
        assert!(!tree.is_ancestor(1, 999));
        assert!(tree.is_ancestor(1, 0));
    }

    #[test]
    fn composite_view_merges_disjoint_tiles_and_isolates_crashed_subframe() {
        let mut tree = FrameTree::default();
        let parent_key = canvas_key(0, 0);
        let child_key = canvas_key(FRAME_SLOT_STRIDE, 0);
        let parent_list = Arc::new(DisplayList {
            revision: u64::MAX - 1,
            items: PaintItems::from_segments(vec![Arc::from([PaintItem::Image {
                node: 0,
                bounds: Rect::new(0., 0., 200., 200.),
                clip: Rect::new(0., 0., 200., 200.),
                image: parent_key,
                fit: ObjectFit::Fill,
                frame: 0,
            }])]),
            ..Default::default()
        });
        let parent_view = PageView {
            applied: 1,
            update: None,
            wants_frame: false,
            gliding: vec![],
            ime_rect: None,
            drop_effect: None,
            display_list: Some(parent_list),
            images: Arc::new(ImageTable::from_rgba_tiles([(
                parent_key,
                1,
                1,
                Arc::from([255u8, 0, 0, 255]),
            )])),
            videos: Arc::default(),
            open_select: None,
        };
        let child_list = Arc::new(DisplayList {
            revision: u64::MAX - 2,
            items: PaintItems::from_segments(vec![Arc::from([PaintItem::Image {
                node: 0,
                bounds: Rect::new(0., 0., 100., 80.),
                clip: Rect::new(0., 0., 100., 80.),
                image: child_key,
                fit: ObjectFit::Fill,
                frame: 0,
            }])]),
            ..Default::default()
        });
        let child_view = CachedView {
            applied: 1,
            wants_frame: false,
            gliding: vec![],
            ime_rect: Some(Rect::new(5., 10., 2., 16.)),
            drop_effect: None,
            display_list: Some(child_list),
            images: Arc::new(ImageTable::from_rgba_tiles([(
                child_key,
                1,
                1,
                Arc::from([0u8, 0, 255, 255]),
            )])),
            videos: Arc::default(),
            open_select: None,
        };
        let parent_view2 = CachedView::from_view(&parent_view).into_view(None);
        tree.frames.insert(
            1,
            RemoteFrameNode {
                token: 1,
                parent: 0,
                owner_node: 10,
                depth: 1,
                slot_index: 1,
                url: "https://child.example/".into(),
                sandbox: SandboxFlags::NONE,
                name: String::new(),
                geometry: Some(fake_overlay(10, Rect::new(40., 30., 100., 80.), false)),
                last_viewport: None,
                visible: true,
                keep_alive: false,
                process: None,
                crashed: false,
                view: Some(child_view),
                pending_redirect: Arc::default(),
                child_geometries: Vec::new(),
            },
        );
        tree.order.push(1);
        tree.focused_frame = Some(1);

        let composed = tree.compose(Some(parent_view)).unwrap();
        // Both parent and child tiles are merged with zero collisions.
        assert!(composed.images.rgba_tile(parent_key).is_some());
        assert!(composed.images.rgba_tile(child_key).is_some());
        // Focused OOPIF IME caret rect is translated into window space (40+5, 30+10).
        assert_eq!(composed.ime_rect, Some(Rect::new(45., 40., 2., 16.)));
        // Child tile item is translated by (40, 30) and sits AFTER parent tile (overlay).
        let list = composed.display_list.unwrap();
        assert!(super::super::super::process::is_projected_frame(&list));
        let child_img = list
            .items
            .iter()
            .find_map(|i| match i {
                PaintItem::Image { bounds, image, .. } if *image == child_key => Some(*bounds),
                _ => None,
            })
            .expect("translated child tile");
        assert_eq!(child_img, Rect::new(40., 30., 100., 80.));

        // Simulate child crash -> renders neutral placeholder box while parent stays intact.
        tree.frames.get_mut(&1).unwrap().crashed = true;
        tree.frames.get_mut(&1).unwrap().view = None;
        let crashed_composed = tree.compose(Some(parent_view2)).unwrap();
        assert!(crashed_composed.images.rgba_tile(parent_key).is_some());
        assert!(
            crashed_composed.display_list.unwrap().items.iter().any(
                |i| matches!(i, PaintItem::Box(b) if b.bounds == Rect::new(40., 30., 100., 80.))
            )
        );
    }
}

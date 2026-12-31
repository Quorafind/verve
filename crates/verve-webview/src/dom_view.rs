//! One window's page: the display list its renderer published, drawn by [`DomElement`], and
//! scrolled ahead of the renderer by the wheel.
//!
//! The renderer lays the page out on its own thread (`verve-layout`) and says what to draw as a
//! [`DisplayList`]. The view keeps the last one it was given. A wheel turned over it moves the
//! nearest container that can move at once (the offset kept here is the *prediction*, and the
//! frames of the list are moved by it), and is told to the renderer as
//! [`ToRendererInput::Wheel`]; the renderer's own offsets arrive with its next list and win.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, AppContext as _, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, ParentElement, Render, Rgba, Styled, Window,
    div, rgb,
};
use verve_dom::{NodeId, Rect, Snapshot};
use verve_layout::{Cursor, DisplayList, Glides, ImageTable, TextMeasurer};
use verve_page::{
    HoverNotice, LiveVideoFrames, PageInput as ToRendererInput, PointerKind, VideoFrameTable,
};

use crate::app_region::{self, AppRegion};
use crate::dom_element::DomElement;
use crate::drop;
use crate::echo::Echo;
use crate::frame_stats::FrameStats;
use crate::ime::{self, ImeBridge};
use crate::input::{self, Input};
use crate::pictures::Pictures;
use crate::plan::{self, Plan};
use crate::popup;

mod frost;

/// What is called as each frame of a window is built.
pub type Drawn = Rc<dyn Fn(&Window, Option<Rect>)>;

/// What a window tells the page under it.
pub type Tell = Rc<dyn Fn(ToRendererInput)>;

/// Read-only handle into a [`DomView`]'s current display list and predicted scroll offsets,
/// allowing host overlays (such as DevTools highlight or element pickers) to hit-test and inspect
/// geometry without coupling `verve-webview` to a specific inspector implementation.
#[derive(Clone)]
pub struct DomReadHandle(Rc<RefCell<DomState>>);

impl DomReadHandle {
    /// 当前文档已发布的只读快照。导航期间旧页面会短暂留在屏幕上，
    /// 不允许检查器把它的节点编号当作新文档的目标。
    pub fn snapshot(&self) -> Option<Snapshot> {
        let state = self.0.borrow();
        if state.waiting_for_snapshot || state.waiting_for_list {
            return None;
        }
        state.snapshot.clone()
    }

    /// 网页左上角在 GPUI 窗口中的逻辑像素位置，与鼠标事件转换使用同一原点。
    pub fn window_origin(&self) -> [f32; 2] {
        let origin = self.0.borrow().input.origin;
        [f32::from(origin.x), f32::from(origin.y)]
    }

    /// 宿主浮层正在截获指针时，不允许自动化把点击发送给浮层下面的网页。
    pub fn pointer_blocked(&self) -> bool {
        let state = self.0.borrow();
        state.picking || state.popup.is_some() || state.pick.is_some()
    }

    /// Current display list shown by the view, if any.
    pub fn list(&self) -> Option<Arc<DisplayList>> {
        self.0.borrow().list.clone()
    }

    /// Hit-tests `(x, y)` in page CSS pixels against the current display list and predicted scrolls.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<NodeId> {
        let state = self.0.borrow();
        if state.clipped_by_viewport(x, y) {
            return None;
        }
        let predicted = &state.predicted;
        state
            .list
            .as_ref()?
            .hit_test(x, y, &|node| predicted.get(&node).copied())
    }

    /// Runs `f` with the current display list and predicted scroll offset lookup.
    pub fn with_predicted<R>(
        &self,
        f: impl FnOnce(&DisplayList, &dyn Fn(NodeId) -> Option<[f32; 2]>) -> R,
    ) -> Option<R> {
        let state = self.0.borrow();
        let list = state.list.as_ref()?;
        let predicted = &state.predicted;
        Some(f(list, &|node| predicted.get(&node).copied()))
    }
}

/// Host-supplied overlay element rendered above the page.
pub type OverlayFn = Rc<dyn Fn(&DomReadHandle) -> AnyElement>;

/// A plan with the list and the stamps (predicted offsets, echo) it was made for.
type Planned = (Arc<DisplayList>, (u64, u64), Rc<Plan>);

/// What the view and its element share.
#[derive(Default)]
pub(crate) struct DomState {
    pub list: Option<Arc<DisplayList>>,
    /// The offsets the wheel scrolled containers to since the list came.
    pub predicted: HashMap<NodeId, [f32; 2]>,
    /// The containers a mouse wheel is easing: the prediction follows their curve, a frame at a
    /// time, until they arrive or the renderer says it is not easing them.
    pub(crate) glides: Glides,
    /// The number of the job of the last wheel that predicted an offset: a list the page made
    /// before it ran that job (a frame's view, with the old offsets) does not end the prediction.
    pub predicted_job: u64,
    /// Counts the changes of `predicted`, so a plan is made again only when it must be.
    generation: u64,
    /// What the list comes to under the predicted offsets, for the list and the generation it was
    /// made for.
    plan: Option<Planned>,
    pub pictures: Pictures,
    /// What the page has decoded.
    pub images: Arc<ImageTable>,
    /// How big the page was drawn, in CSS pixels.
    pub viewport: (f32, f32),
    viewport_corners: [f32; 4],
    pub tell: Option<Tell>,
    pub stats: Option<FrameStats>,
    /// When the last frame began to be built, for the `frame` events of `--trace`.
    pub last_frame: Option<std::time::Instant>,
    /// The page as its renderer last published it: what a link, a field and a cursor are read from.
    pub snapshot: Option<Snapshot>,
    /// Where a candidate window goes: the caret's box in the page.
    pub ime_rect: Option<Rect>,
    /// Whether the inspector's element picker has the pointer: the page hears nothing then.
    pub picking: bool,
    /// What takes the keyboard for the page: the window's input goes to its element.
    pub focus: Option<FocusHandle>,
    /// The platform's text input into the page.
    pub ime: Option<Entity<ImeBridge>>,
    /// The pointer, the keys and what they reported.
    pub input: Input,
    /// The cursor an `auto` box shows, by node, for the snapshot it was worked out from.
    auto_cursors: HashMap<NodeId, Cursor>,
    /// What a pointer over the text node of a run is over, by text node, for the snapshot it was
    /// worked out from: the element and its cursor, `None` if the element takes no pointer.
    text_cursors: HashMap<NodeId, Option<(NodeId, Cursor)>>,
    /// Whether the input method is composing (the bridge sets it).
    pub composing: bool,
    /// The next frame registers no input handler, so that GPUI ends an input method composition
    /// the page has already ended (the focus moved while it was composing).
    pub ime_pause: bool,
    /// The parts of the window that drag it (`-webkit-app-region: drag`, minus the `no-drag` holes).
    pub drag_area: Vec<Rect>,
    /// When the caret of the focused field last moved.
    pub blink: crate::controls::Blink,
    /// The pop-up of a drop-down that is open.
    pub popup: Option<crate::popup::Popup>,
    /// The pop-up of a colour, date or time input that is open.
    pub pick: Option<crate::picker::Picker>,
    /// The document the page shows, by the number the hub gives it: the node numbers of a pop-up's
    /// select mean nothing in another one.
    pub document: u64,
    /// 切换文档时先保留旧画面，等待新文档的 DOM 和绘制清单都到达后才允许导出。
    waiting_for_snapshot: bool,
    waiting_for_list: bool,
    /// 视频的节点 ID 和序号只在所属文档内有效。
    video_document: u64,
    /// What was typed since the page last answered, shown over its field ([`crate::echo`]).
    pub echo: RefCell<Echo>,
    /// How far the page had run when it published `snapshot`.
    pub applied: u64,
    /// The number of the job the last input sent became, set by whatever sent it.
    pub last_job: Rc<Cell<u64>>,
    /// Moves when the echo does, so that a plan made without it is made again.
    echo_stamp: Cell<u64>,
    /// Shapes the text the echo draws.
    pub measurer: Option<Arc<dyn TextMeasurer>>,
    /// Direct media backend handle used to report physical `<video>` display sizes so hardware
    /// frame grabbers avoid oversampling 1080p/4K frames when playing in a smaller window.
    pub live_videos: Option<Arc<LiveVideoFrames>>,
}

impl DomState {
    /// 无圆角的独立宿主仍可在首帧前用清单直接命中，画布范围由宿主处理。
    pub(crate) fn clipped_by_viewport(&self, x: f32, y: f32) -> bool {
        self.viewport_corners != [0.; 4]
            && !plan::viewport_contains(self.viewport.into(), self.viewport_corners, [x, y])
    }

    /// 不同宿主可能先发清单，也可能先发视频。以首个到达者为切换点，
    /// 保留旧页面的最后一帧等待导航，并避免清掉已经收到的新视频。
    fn sync_video_document(&mut self) {
        if self.video_document != self.document {
            self.pictures.clear_videos();
            self.video_document = self.document;
        }
    }

    /// The wheel moved `node` to `to`.
    pub(crate) fn predict(&mut self, node: NodeId, to: [f32; 2]) {
        self.predicted.insert(node, to);
        self.generation += 1;
    }

    pub(crate) fn bump_generation(&mut self) {
        self.generation += 1;
    }

    /// The mouse wheel, at `stamp`, takes `node` to `to` along a curve, on from where one it is on
    /// has it: the renderer's curve, which starts at the same instant.
    pub(crate) fn glide(&mut self, node: NodeId, to: [f32; 2], stamp: std::time::Instant) {
        let shown = self.predicted.get(&node).copied();
        let here = shown.or_else(|| self.list.as_ref()?.scrolls.get(&node).copied());
        self.glides.aim(node, here.unwrap_or_default(), to, stamp);
    }

    /// The renderer says which containers it is easing. Once the page has run every wheel sent, one
    /// it is not easing was not moved by a wheel (the page prevented it, or something else
    /// scrolled the container) or has arrived: the prediction of it ends.
    pub(crate) fn hear_glides(&mut self, gliding: &[NodeId]) {
        if self.applied >= self.predicted_job {
            self.glides.retain(|node| gliding.contains(&node));
        }
    }

    /// Moves the prediction of each glide to where its curve has it. Answers whether any goes on.
    pub(crate) fn step_glides(&mut self, now: std::time::Instant) -> bool {
        for (node, at) in self.glides.step(now) {
            self.predict(node, at);
        }
        !self.glides.is_empty()
    }

    /// The cursor a pointer over `node` shows, given what its box asks for: `auto` is worked out
    /// from the page (a link, a field) once per snapshot.
    pub(crate) fn cursor_of(&mut self, node: NodeId, asked: Cursor) -> Cursor {
        if asked != Cursor::Auto {
            return asked;
        }
        if let Some(known) = self.auto_cursors.get(&node) {
            return *known;
        }
        let shown = crate::cursor::resolve(self.snapshot.as_ref(), node, asked);
        self.auto_cursors.insert(node, shown);
        shown
    }

    /// What a pointer over a run of the text node `text` is over: the element the text is in
    /// (what an event targets, as in Chromium, where a hit on text is a hit on its parent) and
    /// the cursor, or `None` when the element takes no pointer (`pointer-events: none`). Worked
    /// out once per element and snapshot. The cursor is the `cursor` of the text's element, as the page's style
    /// has it (the element's box asks for the same), and where that is `auto` the I-beam if the
    /// text can be selected ([`crate::cursor::selectable`]).
    pub(crate) fn text_cursor(&mut self, text: NodeId) -> Option<(NodeId, Cursor)> {
        if let Some(known) = self.text_cursors.get(&text) {
            return *known;
        }
        let made = self.work_out_text_cursor(text);
        self.text_cursors.insert(text, made);
        made
    }

    fn work_out_text_cursor(&mut self, text: NodeId) -> Option<(NodeId, Cursor)> {
        let (element, asked) = {
            let snapshot = self.snapshot.as_ref()?;
            let element = crate::cursor::element_of(snapshot, text);
            // The text a `::before` or `::after` generates is the pseudo-element's own: its
            // `pointer-events` and `cursor` count, and the pointer is over its source.
            if snapshot.style(element, "pointer-events").map(str::trim) == Some("none") {
                return None;
            }
            let asked = snapshot
                .style(element, "cursor")
                .map_or(Cursor::Auto, Cursor::parse);
            (
                snapshot
                    .pseudo_source(element)
                    .map_or(element, |(source, _)| source),
                asked,
            )
        };
        let shown = self.cursor_of(element, asked);
        let over_text = asked == Cursor::Auto
            && shown == Cursor::Default
            && crate::cursor::selectable(self.snapshot.as_ref(), element);
        Some((element, if over_text { Cursor::Text } else { shown }))
    }

    /// What the list comes to now: kept from the frame before while the list and the predicted
    /// offsets are the same, since the frame is built from it twice (hitboxes, shapes).
    pub(crate) fn plan(&mut self) -> Option<Rc<Plan>> {
        let list = self.list.clone()?;
        let _timed = crate::frame_stats::Timer::start(crate::frame_stats::Busy::Plan);
        let (width, height) = self.viewport;
        let stamp = (
            self.generation,
            self.echo_stamp.get()
                ^ (u64::from(width.to_bits()) << 32 | u64::from(height.to_bits())),
        );
        if let Some((seen, was, plan)) = &self.plan
            && Arc::ptr_eq(seen, &list)
            && *was == stamp
        {
            return Some(Rc::clone(plan));
        }
        let predicted = &self.predicted;
        let echoed = self.echoed(&list);
        let drawn = echoed.as_ref().unwrap_or(&list);
        let offsets = |node| predicted.get(&node).copied();
        // What lies outside the window is not drawn, so it is left out of the plan, unless the
        // window has no size yet.
        let made = Rc::new(if width > 0. && height > 0. {
            plan::plan_within(drawn, &offsets, Rect::new(0., 0., width, height))
        } else {
            plan::plan(drawn, &offsets)
        });
        self.plan = Some((list, stamp, Rc::clone(&made)));
        Some(made)
    }

    /// `list` with what was typed since the page last answered laid over its field, if any was.
    fn echoed(&self, list: &DisplayList) -> Option<DisplayList> {
        let echo = self.echo.borrow();
        if !echo.active() {
            return None;
        }
        echo.over(list, self.snapshot.as_ref()?, self.measurer.as_deref()?)
    }

    /// An input was sent: the echo hears of it, with the job it became. Answers whether what is
    /// shown over the page changed, which means that the window is to be drawn again.
    pub(crate) fn sent(&self, input: &ToRendererInput) -> bool {
        let job = self.last_job.get();
        let view = (self.snapshot.as_ref(), self.applied);
        let changed = self.echo.borrow_mut().note(input, job, view);
        if changed {
            self.echo_stamp.set(self.echo_stamp.get() + 1);
        }
        changed
    }

    /// Tells the page `input`, and the echo. Answers whether the echo changed.
    pub(crate) fn tell(&self, input: ToRendererInput) -> bool {
        let Some(tell) = &self.tell else {
            return false;
        };
        let echoes = match &input {
            ToRendererInput::Key { .. }
            | ToRendererInput::Text(_)
            | ToRendererInput::Composition(_) => true,
            ToRendererInput::Pointer { kind, pointer, .. } => match kind {
                PointerKind::Down | PointerKind::Up => true,
                PointerKind::Move => pointer.buttons != 0,
                _ => false,
            },
            _ => false,
        };
        let kept = echoes.then(|| input.clone());
        tell(input);
        kept.is_some_and(|kept| self.sent(&kept))
    }
}

/// What showing a list changed.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Shown {
    /// The list was the one already shown, and no prediction was waiting to be undone.
    Unchanged,
    /// The list was the same, and the renderer's offsets took the place of a prediction.
    Redraw,
    /// A list that was not shown before.
    New,
}

/// What a window draws: the page as it was last published.
pub struct DomView {
    state: Rc<RefCell<DomState>>,
    /// 跟随当前宿主窗口。视图转移或销毁时一并取消旧窗口的监听。
    presentation: Option<(gpui::WindowId, gpui::Subscription)>,
    /// What shows where the page has no background of its own: `None` is a transparent window.
    background: Option<Rgba>,
    /// 首份文档到来之前不铺 `background`，露出宿主自己的底色。
    bare_until_shown: bool,
    prefers_dark: bool,
    regions: Vec<AppRegion>,
    /// Called as each frame is built: how the window knows its first one.
    drawn: Option<Drawn>,
    /// Optional host-supplied highlight overlay drawn over the page (e.g. DevTools box model).
    highlight: Option<OverlayFn>,
    /// Optional host-supplied pointer-capturing overlay drawn over the page (e.g. element picker).
    picker: Option<OverlayFn>,
}

impl Drop for DomView {
    /// The text-input bridge holds the view's state as the state holds the bridge: without
    /// letting go of it here the two keep each other alive, and with them the host's callbacks
    /// and whatever they reach (a browser tab's page, for one).
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.try_borrow_mut() {
            state.ime = None;
            state.tell = None;
            state.input.keys = None;
            state.input.report = None;
        }
    }
}

impl DomView {
    /// A view with nothing to draw yet, over `background` (`None` for a window that is transparent).
    pub fn new(background: Option<Rgba>) -> Self {
        let state = DomState {
            stats: FrameStats::from_env(),
            ..DomState::default()
        };
        let mut view = Self {
            state: Rc::new(RefCell::new(state)),
            presentation: None,
            background: None,
            bare_until_shown: false,
            prefers_dark: false,
            regions: Vec::new(),
            drawn: None,
            highlight: None,
            picker: None,
        };
        view.set_background(background);
        view
    }

    /// Returns a read-only handle into the current display list and predicted scroll offsets.
    pub fn read_handle(&self) -> DomReadHandle {
        DomReadHandle(Rc::clone(&self.state))
    }

    /// 分屏调宽时复用同一份页面内容，保留焦点，输入交由宿主处理。
    /// 仅当前绘制元素处于预览模式，取消或切换页面无需恢复全局状态。
    pub fn resize_preview(&self) -> AnyElement {
        let mut page = div().size_full();
        if let Some(focus) = self.focus_handle() {
            page = page.track_focus(&focus);
        }
        if let Some(background) = self.page_background() {
            page = page.bg(background);
        }
        page.child(DomElement::preview(Rc::clone(&self.state)))
            .into_any_element()
    }

    /// 宿主绘制的视口圆角，单位为页面逻辑像素，顺序为左上、右上、右下、左下。
    /// 不改变网页布局或绘制清单。默认全零，退出圆角模式时也传全零。
    pub fn set_viewport_corners(&self, radii: [f32; 4]) {
        self.state.borrow_mut().viewport_corners = radii;
    }

    /// 导出帧时与视口尺寸一起读取，避免后台命中依赖当前窗口状态。
    pub fn viewport_corners(&self) -> [f32; 4] {
        self.state.borrow().viewport_corners
    }

    /// Draws an optional host overlay (such as an inspector box highlight) over the page.
    pub fn set_highlight_overlay(&mut self, highlight: Option<OverlayFn>) {
        self.highlight = highlight;
    }

    /// Gives the view the keyboard handle and the text input its window needs; called once, as
    /// the view is made.
    pub fn attach(&mut self, cx: &mut Context<Self>) {
        let ime = cx.new(|_| ImeBridge::new(Rc::clone(&self.state)));
        let mut state = self.state.borrow_mut();
        state.focus = Some(cx.focus_handle());
        state.ime = Some(ime);
    }

    /// The keyboard handle of the page, for the window to give the focus to.
    pub fn focus_handle(&self) -> Option<FocusHandle> {
        self.state.borrow().focus.clone()
    }

    /// Keeps the page as its renderer published it, and where the caret is. Answers whether the
    /// field with the keyboard or the caret moved, which the platform's text input must hear of.
    pub fn set_page(
        &mut self,
        snapshot: Snapshot,
        (caret, applied, gliding): (Option<Rect>, u64, &[NodeId]),
    ) -> bool {
        let mut state = self.state.borrow_mut();
        // Job numbers count from 1 in each isolate: a lower `applied` is a new one, whose page
        // knows nothing of what was typed for the old.
        let restarted = applied < state.applied;
        if restarted {
            state.predicted_job = 0;
            state.glides = Glides::default();
        }
        state.applied = applied;
        state.hear_glides(gliding);
        let settled = if restarted {
            state.echo.replace(Echo::default()).active()
        } else {
            state.echo.borrow_mut().settle(applied)
        };
        if settled {
            state.echo_stamp.set(state.echo_stamp.get() + 1);
        }
        let before = state.snapshot.as_ref().map(ime::editable_focus);
        let after = ime::editable_focus(&snapshot);
        if state
            .snapshot
            .as_ref()
            .is_none_or(|seen| seen.revision != snapshot.revision)
        {
            state.auto_cursors.clear();
            state.text_cursors.clear();
        }
        // A composition left open by a focus change is over (the page ended it): the next frame
        // gives the platform no handler, which finishes the composition on its side. The typed
        // characters waited for are not forgotten: their text may still be on its way.
        if before != Some(after) && std::mem::take(&mut state.composing) {
            state.ime_pause = true;
        }
        state.snapshot = Some(snapshot.without_media_payloads());
        state.waiting_for_snapshot = false;
        let moved = state.ime_rect != caret;
        state.ime_rect = caret;
        // The select of an open pop-up may have lost the focus, or be gone.
        let popup = state.popup.is_some() || state.pick.is_some();
        popup::sync(&mut state);
        moved || popup || settled || state.echo.borrow().active() || before != Some(after)
    }

    /// Lightweight acknowledgement when the page processed inputs or advanced a frame without
    /// producing a new DOM snapshot (e.g. video-only frame or no-op input).
    pub fn ack_frame(&mut self, applied: u64, gliding: &[NodeId]) -> bool {
        let mut state = self.state.borrow_mut();
        let restarted = applied < state.applied;
        if restarted {
            state.predicted_job = 0;
            state.glides = Glides::default();
        }
        state.applied = applied;
        state.hear_glides(gliding);
        let settled = if restarted {
            state.echo.replace(Echo::default()).active()
        } else {
            state.echo.borrow_mut().settle(applied)
        };
        if settled {
            state.echo_stamp.set(state.echo_stamp.get() + 1);
        }
        let predicted = !state.predicted.is_empty() && state.applied >= state.predicted_job;
        if predicted {
            state.predicted.clear();
            state.generation += 1;
        }
        settled || predicted
    }

    /// Gives the view what shapes the text the echo draws, and the cell in which whatever sends
    /// an input leaves the number of the job it became.
    pub fn set_echo(&mut self, measurer: Arc<dyn TextMeasurer>, jobs: Rc<Cell<u64>>) {
        let mut state = self.state.borrow_mut();
        state.measurer = Some(measurer);
        state.last_job = jobs;
    }

    /// The page shows the document `generation`: a pop-up that belongs to an earlier one goes.
    /// Answers whether one did.
    pub fn note_document(&mut self, generation: u64) -> bool {
        let mut state = self.state.borrow_mut();
        let changed = std::mem::replace(&mut state.document, generation) != generation;
        if !changed {
            return false;
        }
        state.waiting_for_snapshot = true;
        state.waiting_for_list = true;
        state.input.reset_buttons();
        // What was typed for the old document is shown over nothing of the new one's.
        let echoed = state.echo.replace(Echo::default()).active();
        if echoed {
            state.echo_stamp.set(state.echo_stamp.get() + 1);
        }
        state.live_videos = None;
        state.pick.take().is_some() | state.popup.take().is_some() | echoed
    }

    /// Opens the pop-up of the drop-down `select`, which the page asked for. Answers whether it
    /// opened.
    pub fn open_popup(&mut self, select: NodeId) -> bool {
        let mut state = self.state.borrow_mut();
        popup::open_under(&mut state, select) || crate::picker::open_under(&mut state, select)
    }

    /// Closes the pop-up, if one is open. Answers whether one was.
    pub fn close_popup(&mut self) -> bool {
        let mut state = self.state.borrow_mut();
        state.pick.take().is_some() | state.popup.take().is_some()
    }

    /// Reports the GPU/CPU picture caches currently held by this view.
    pub fn memory(&self) -> Vec<(&'static str, u64)> {
        self.state.borrow().pictures.memory()
    }

    /// Releases undrawn (`idle > 0`) and retired sprite-atlas textures plus the thread-local SVG
    /// pixmap cache once a foreground page has settled idle, without altering the visible frame.
    pub fn trim_idle_caches(&mut self, window: &mut Window) {
        self.state.borrow_mut().pictures.trim_idle_now(window);
    }

    fn sync_presentation(&mut self, window: &mut Window) -> bool {
        let mut state = self.state.borrow_mut();
        let visible = window.is_visible();
        if !visible {
            state.plan = None;
        }
        state.pictures.set_visibility(visible, window)
    }

    fn observe_presentation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = window.window_handle().window_id();
        if self
            .presentation
            .as_ref()
            .is_some_and(|(seen, _)| *seen == id)
        {
            return;
        }
        // 初始隐藏的窗口不一定收到可见性变更事件。仍保留预布局和宿主首绘回调。
        crate::observe_window_buffers(window);
        self.sync_presentation(window);
        let subscription = cx.observe_window_visibility(window, |view, visibility, window, cx| {
            let had_images = view.sync_presentation(window);
            if visibility.is_visible() {
                // 静态页面可能没有下一次发布。使用最新的清单、图片和视频重建首帧。
                window.refresh();
                cx.notify();
            } else if had_images {
                HiddenWindows::schedule(window, cx);
            }
        });
        self.presentation = Some((id, subscription));
    }

    /// Releases all GPU atlas textures and cached paint/snapshot trees held by this view (e.g.
    /// when a tab closes or hibernates in the background). The next published `PageView` rebuilds
    /// them seamlessly when the tab becomes active again.
    pub fn release_surface(&mut self, window: &mut Window) {
        let mut state = self.state.borrow_mut();
        state.pictures.clear_all(window);
        state.input.reset_buttons();
        state.list = None;
        state.plan = None;
        state.snapshot = None;
        state.images = Arc::new(ImageTable::default());
        state.auto_cursors.clear();
        state.auto_cursors.shrink_to_fit();
        state.text_cursors.clear();
        state.text_cursors.shrink_to_fit();
        state.predicted.clear();
        state.glides = Glides::default();
        state.drag_area.clear();
        state.popup = None;
        state.pick = None;
    }

    /// Where the keys and what the pointer shows go.
    pub fn on_keys(&mut self, keys: Rc<dyn Fn(bool, verve_dom::Key)>) {
        self.state.borrow_mut().input.keys = Some(keys);
    }

    /// Where the cursor and the link under the pointer are reported.
    pub fn on_hover(&mut self, report: Rc<dyn Fn(HoverNotice)>) {
        self.state.borrow_mut().input.report = Some(report);
    }

    /// Takes the pointer for a host-supplied picking overlay, or gives it back.
    pub fn set_picker_overlay(&mut self, picker: Option<OverlayFn>) {
        self.state.borrow_mut().picking = picker.is_some();
        self.picker = picker;
    }

    /// 新标签页在内容到来之前显示宿主的底色，深色界面里不会先闪一下白。
    pub fn bare_until_shown(&mut self) {
        self.bare_until_shown = true;
    }

    /// 系统是否偏好深色。同时支持两种配色的网页据此决定底色。
    pub fn set_prefers_dark(&mut self, dark: bool) {
        self.prefers_dark = dark;
    }

    fn page_background(&self) -> Option<Rgba> {
        let state = self.state.borrow();
        if self.bare_until_shown && state.snapshot.is_none() {
            return None;
        }
        self.background.map(|background| {
            // 宿主指定了其他颜色时以它为准，默认的白纸才跟随网页的配色。
            if background == white() {
                let [r, g, b, a] =
                    verve_layout::canvas_color(state.snapshot.as_ref(), self.prefers_dark);
                Rgba { r, g, b, a }
            } else {
                background
            }
        })
    }

    /// The color under the page, `None` for none.
    pub fn set_background(&mut self, background: Option<Rgba>) {
        self.background = background;
        self.state.borrow_mut().pictures.backing =
            background.map_or([0.; 4], |color| [color.r, color.g, color.b, color.a]);
    }

    /// The parts of the window that drag it: they come from the display list's hitboxes.
    pub fn set_app_regions(&mut self, regions: Vec<AppRegion>) {
        self.state.borrow_mut().drag_area = app_region::drag_area(&regions);
        self.regions = regions;
    }

    /// Calls `drawn` each time a frame is built.
    pub fn on_draw(&mut self, drawn: Drawn) {
        self.drawn = Some(drawn);
    }

    /// Tells the page what a person does to the window with `tell`.
    pub fn on_input(&mut self, tell: Tell) {
        self.state.borrow_mut().tell = Some(tell);
    }

    /// Draws `list` from the next frame on. The renderer's offsets win over the ones the wheel
    /// predicted, so every list that arrives ends the prediction, also the one that is already
    /// shown: that is what a wheel the page prevented, or one that moved nothing, publishes. Not a
    /// list the page published before it ran the wheel's job (`applied` is the last it ran): a
    /// page that runs an animation frame publishes a view each frame, with the offsets of before.
    pub fn show(&mut self, list: Arc<DisplayList>) -> Shown {
        let shown = self.show_list(list);
        if shown != Shown::Unchanged {
            // An open pop-up follows its select to where the new list has it.
            popup::sync(&mut self.state.borrow_mut());
        }
        shown
    }

    fn show_list(&mut self, list: Arc<DisplayList>) -> Shown {
        let mut state = self.state.borrow_mut();
        state.sync_video_document();
        state.waiting_for_list = false;
        let mut sticky_cleared = false;
        if !list.sticky_scrolls.is_empty() {
            for &node in list.sticky_scrolls.iter() {
                state.glides.end(node);
                if state.predicted.remove(&node).is_some() {
                    sticky_cleared = true;
                }
            }
        }
        let predicted = !state.predicted.is_empty() && state.applied >= state.predicted_job;
        if predicted {
            state.predicted.clear();
        }
        if predicted || sticky_cleared {
            state.generation += 1;
        }
        // Lists are numbered across the process, so one number is one list.
        if state
            .list
            .as_ref()
            .is_some_and(|seen| seen.revision == list.revision)
        {
            return if predicted || sticky_cleared {
                Shown::Redraw
            } else {
                Shown::Unchanged
            };
        }
        state.list = Some(list);
        Shown::New
    }

    /// Draws the pictures in `table` from the next frame on. Answers whether it is not the table
    /// already shown.
    pub fn show_images(&mut self, table: Arc<ImageTable>) -> bool {
        let mut state = self.state.borrow_mut();
        if Arc::ptr_eq(&state.images, &table) {
            return false;
        }
        state.images = Arc::clone(&table);
        state.pictures.set_table(table);
        true
    }

    /// Updates the live video frame table without touching the display list or rebuilding the
    /// paint plan. Returns `true` when any frame changed and the window should repaint.
    pub fn show_videos(&mut self, table: Arc<VideoFrameTable>) -> bool {
        let mut state = self.state.borrow_mut();
        state.sync_video_document();
        state.pictures.set_videos(table)
    }

    /// Applies an incremental direct-channel video update with zero-copy frame transfer.
    pub fn show_live_videos(&mut self, table: VideoFrameTable, removed: &[NodeId]) -> bool {
        let mut state = self.state.borrow_mut();
        state.sync_video_document();
        state.pictures.apply_live_videos(table, removed)
    }

    /// Attaches the current document's [`LiveVideoFrames`] channel so painted `<video>` elements
    /// report their physical display box to the hardware frame grabber.
    pub fn set_live_video_sink(&mut self, sink: Option<Arc<LiveVideoFrames>>) {
        let mut state = self.state.borrow_mut();
        let same = match (&state.live_videos, &sink) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same {
            state.live_videos = sink;
        }
    }

    /// The pictures the window draws.
    pub fn images(&self) -> Arc<ImageTable> {
        Arc::clone(&self.state.borrow().images)
    }

    /// 导出时才复制直通视频的当前像素，普通视频帧仍与页面共享。
    pub fn videos(&self) -> Arc<VideoFrameTable> {
        self.state.borrow().pictures.capture_videos()
    }

    /// 仍在显示上个文档，直通视频应留在解码通道，直到新文档的首帧到达。
    pub fn waiting_for_document(&self) -> bool {
        self.state.borrow().waiting_for_list
    }

    /// 用于离线截图和几何导出的当前帧，包含尚未被渲染线程确认的滚动。
    /// 仅供读取，保留原始 revision，不得传回 `show`。
    pub fn capture_list(&self) -> Option<Arc<DisplayList>> {
        let state = self.state.borrow();
        if state.waiting_for_list || state.waiting_for_snapshot {
            return None;
        }
        let mut list = state.list.clone()?;
        if !state.predicted.is_empty() {
            Arc::make_mut(&mut list).scrolls.extend(&state.predicted);
        }
        Some(list)
    }

    /// The list the window draws.
    pub fn list(&self) -> Option<Arc<DisplayList>> {
        self.state.borrow().list.clone()
    }

    /// How big the page was drawn last, in CSS pixels; zero before the first frame.
    pub fn viewport(&self) -> (f32, f32) {
        self.state.borrow().viewport
    }

    /// 当前文档最后一次发布的布局尺寸。窗口快速缩放时只读取尺寸，不克隆 DOM 快照。
    pub fn published_viewport(&self) -> Option<(f32, f32)> {
        let state = self.state.borrow();
        if state.waiting_for_snapshot || state.waiting_for_list {
            return None;
        }
        state.snapshot.as_ref().map(|s| s.viewport)
    }

    /// The color under the page.
    pub fn background(&self) -> Option<Rgba> {
        self.background
    }
}

/// Electron's white: what a window shows until its page or its `backgroundColor` says otherwise.
pub fn white() -> Rgba {
    rgb(0x00ff_ffff)
}

/// 分屏中多个视图共享一个窗口，合并同轮隐藏通知。关闭窗口时也要移除待办。
#[derive(Default)]
struct HiddenWindows(std::collections::HashSet<gpui::WindowId>);

impl gpui::Global for HiddenWindows {}

impl HiddenWindows {
    fn schedule(window: &Window, cx: &mut gpui::App) {
        let handle = window.window_handle();
        let id = handle.window_id();
        let pending = &mut cx.default_global::<Self>().0;
        if !pending.insert(id) {
            return;
        }
        cx.defer(move |cx| {
            cx.global_mut::<Self>().0.remove(&id);
            let _ = handle.update(cx, |_, window, cx| {
                if window.is_visible() {
                    return;
                }
                // GPUI 延迟释放当前场景引用的纹理。退出视图借用后只更新场景，不呈现，
                // 避免已隐藏的窗口一直等到再次显示才释放上一帧。
                window.refresh();
                window.draw(cx).clear(cx);
            });
        });
    }
}

impl Render for DomView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.observe_presentation(window, cx);
        let hole = {
            let state = self.state.borrow();
            (state.popup.as_ref().map(|popup| popup.rect)).or(state.pick.as_ref().map(|p| p.rect))
        };
        if let Some(drawn) = &self.drawn {
            drawn(window, hole);
        }
        let mut page = div().size_full();
        // The keys go to the page through the window's keyboard handle, whose element this is.
        if let Some(focus) = self.focus_handle() {
            page = page
                .track_focus(&focus)
                .key_context("VervePage")
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, _| {
                    let kind = (true, event.is_held, event.prefer_character_input);
                    if input::key(&this.state, &event.keystroke, kind, &window.modifiers()) {
                        window.refresh();
                    }
                }))
                .on_key_up(cx.listener(|this, event: &KeyUpEvent, window, _| {
                    let kind = (false, false, false);
                    input::key(&this.state, &event.keystroke, kind, &window.modifiers());
                }))
                .on_modifiers_changed(cx.listener(|this, event: &ModifiersChangedEvent, _, _| {
                    input::modifiers_changed(&this.state, event);
                }));
        }
        page = page
            .on_drag_move(cx.listener(
                |this, event: &gpui::DragMoveEvent<gpui::ExternalPaths>, _, cx| {
                    let files = event.drag(cx).paths().to_vec();
                    drop::moved(&mut this.state.borrow_mut(), event.event.position, &files);
                },
            ))
            .on_drop(cx.listener(|this, _: &gpui::ExternalPaths, window, _| {
                drop::dropped(&mut this.state.borrow_mut(), window.mouse_position());
            }));
        if let Some(background) = self.page_background() {
            page = page.bg(background);
        }
        let mut page = page
            .child(DomElement::new(Rc::clone(&self.state)))
            .child(app_region::layer(&self.regions, hole));
        if let Some(popup) = self.state.borrow().popup.as_ref() {
            page = page.child(popup::layer(popup));
        }
        if let Some(open) = self.state.borrow().pick.as_ref() {
            page = page.child(crate::picker::layer(open));
        }
        let read = self.read_handle();
        if let Some(highlight) = &self.highlight {
            page = page.child(highlight(&read));
        }
        if let Some(picker) = &self.picker {
            page = page.child(picker(&read));
        }
        page
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(revision: u64) -> Arc<DisplayList> {
        Arc::new(DisplayList {
            revision,
            ..DisplayList::default()
        })
    }

    #[cfg(feature = "renderer-process")]
    #[gpui::test]
    fn hidden_webview_releases_atlas_and_rebuilds_from_the_latest_tile(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::WindowVisibility::{Hidden, Visible};
        use verve_layout::{ObjectFit, PaintItem, canvas_key};

        let key = canvas_key(1, 0);
        let tile =
            |red| Arc::new(crate::WindowTile::new(2, 2, [0, 0, red, 255].repeat(4)).unwrap());
        let table = |tile: &Arc<crate::WindowTile>| {
            Arc::new(ImageTable::from_bgra_tiles([(key, Arc::clone(tile))]))
        };
        let first = tile(39);
        let next = tile(211);
        let rect = Rect::new(0., 0., 16., 16.);
        let list = Arc::new(DisplayList {
            revision: 7,
            items: vec![PaintItem::Image {
                node: 1,
                bounds: rect,
                clip: rect,
                image: key,
                fit: ObjectFit::Fill,
                frame: 0,
            }]
            .into(),
            ..Default::default()
        });
        let (view, cx) = cx.add_window_view(|_, _| DomView::new(None));
        view.update(cx, |view, cx| {
            view.show_images(table(&first));
            view.show(Arc::clone(&list));
            cx.notify();
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(window.has_image_atlas_entry(&first.image));
        });
        cx.simulate_visibility_change(Hidden);
        cx.update(|window, _| assert!(!window.has_image_atlas_entry(&first.image)));
        view.update(cx, |view, cx| {
            assert!(view.state.borrow().plan.is_none());
            assert!(view.memory().contains(&("pages", 0)));
            assert!(view.show_images(table(&next)));
            assert!(Arc::ptr_eq(&view.list().unwrap(), &list));
            let shot =
                crate::screenshot::render_with(&list, &view.images(), (16, 16), None, &|_| None)
                    .expect("hidden page is still available for capture");
            assert_eq!(shot.pixel(8, 8).unwrap().red(), 211);
            cx.notify();
        });
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(!window.has_image_atlas_entry(&next.image));
        });
        // 不再发布新清单或图片，恢复后的首帧也必须使用隐藏期间更新的图块。
        for _ in 0..2 {
            cx.simulate_visibility_change(Visible);
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                assert!(window.has_image_atlas_entry(&next.image));
                assert!(!window.has_image_atlas_entry(&first.image));
            });
            cx.simulate_visibility_change(Hidden);
            cx.update(|window, _| assert!(!window.has_image_atlas_entry(&next.image)));
        }
    }

    #[gpui::test]
    fn hidden_video_keeps_only_its_current_direct_frame(cx: &mut gpui::TestAppContext) {
        use gpui::WindowVisibility::{Hidden, Visible};
        let (view, cx) = cx.add_window_view(|_, _| DomView::new(None));
        let frame = |seq| {
            VideoFrameTable::new(HashMap::from([(
                1,
                Arc::new(verve_page::VideoFrame {
                    seq,
                    width: 1,
                    height: 1,
                    pixels: Arc::new(vec![seq as u8, 0, 0, 255]),
                }),
            )]))
        };
        view.update(cx, |v, _| assert!(v.show_live_videos(frame(1), &[])));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_visibility_change(Hidden);
        view.update(cx, |v, _| {
            assert_eq!(v.videos().get(1).unwrap().seq, 1);
            for seq in 2..10 {
                assert!(v.show_live_videos(frame(seq), &[]));
            }
            assert!(v.memory().contains(&("retired_bytes", 0)));
        });
        cx.simulate_visibility_change(Visible);
        view.update(cx, |v, _| assert_eq!(v.videos().get(1).unwrap().seq, 9));
    }

    #[test]
    fn viewport_corners_use_fractional_logical_pixels_and_independent_radii() {
        use verve_layout::PaintItem;
        let mut view = DomView::new(None);
        let port = [100.5, 60.25];
        view.state.borrow_mut().viewport = port.into();
        view.show(Arc::new(DisplayList {
            revision: 1,
            items: vec![PaintItem::Hitbox {
                node: 9,
                bounds: Rect::new(0., 0., port[0], port[1]),
                cursor: Cursor::Pointer,
                app_region: None,
            }]
            .into(),
            ..Default::default()
        }));
        let read = view.read_handle();
        assert_eq!(read.hit_test(0., 0.), Some(9));
        view.set_viewport_corners([12.5, 0., 5., 10.]);
        for (x, y, expected) in [
            (0., 0., None),
            (2.5, 5., Some(9)), // 10² + 7.5² = 12.5²
            (2.49, 5., None),
            (100.25, 0., Some(9)),
            (100.5, 0., None),
            (99.5, 58.25, Some(9)),
            (99.5, 58.26, None),
            (1., 58.25, None),
            (50., 60.25, None),
        ] {
            assert_eq!(read.hit_test(x, y), expected, "read handle ({x}, {y})");
            assert_eq!(
                input::hit(&mut view.state.borrow_mut(), x, y).map(|hit| hit.0),
                expected,
                "pointer ({x}, {y})"
            );
        }
        view.set_viewport_corners([0.; 4]);
        assert_eq!(read.hit_test(0., 0.), Some(9));
    }

    #[gpui::test]
    fn viewport_corners_exclude_presses_and_hover_but_complete_page_drags(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{
            Bounds, Empty, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, point, px,
            size,
        };
        let mut view = DomView::new(None);
        view.set_viewport_corners([12.5; 4]);
        view.state.borrow_mut().viewport = (100., 50.);
        let received = Rc::new(RefCell::new(Vec::new()));
        let sink = received.clone();
        view.on_input(Rc::new(move |input| {
            if let ToRendererInput::Pointer { kind, pointer, .. } = input {
                sink.borrow_mut().push((kind, pointer.buttons));
            }
        }));
        let bounds = Bounds::new(point(px(25.5), px(30.)), size(px(100.), px(50.)));
        let corner = point(px(26.), px(30.5));
        let center = point(px(75.), px(55.));
        let press = |position| MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Default::default(),
            click_count: 1,
            first_mouse: false,
        };
        let release = MouseUpEvent {
            button: MouseButton::Left,
            position: corner,
            modifiers: Default::default(),
            click_count: 1,
        };
        let hover = |position| MouseMoveEvent {
            position,
            pressed_button: None,
            modifiers: Default::default(),
        };
        cx.add_window(|_, _| Empty)
            .update(cx, |_, window, cx| {
                let state = &view.state;
                input::mouse_down(state, &press(corner), bounds, window, cx);
                input::mouse_up(state, &release, bounds, window, cx);
                assert!(received.borrow().is_empty());
                input::mouse_move(state, &hover(center), bounds, (window, cx));
                input::mouse_move(state, &hover(corner), bounds, (window, cx));
                input::mouse_move(state, &hover(corner), bounds, (window, cx));
                input::mouse_down(state, &press(center), bounds, window, cx);
                input::mouse_up(state, &release, bounds, window, cx);
            })
            .expect("window input");
        assert_eq!(
            received.borrow().as_slice(),
            &[
                (PointerKind::Move, 0),
                (PointerKind::Leave, 0),
                (PointerKind::Down, 1),
                (PointerKind::Up, 0)
            ]
        );
    }

    #[test]
    fn capture_follows_predicted_offsets_and_excludes_stale_navigation() {
        let mut view = DomView::new(None);
        let original = list(5);
        view.show(original.clone());
        assert!(Arc::ptr_eq(&original, &view.capture_list().expect("frame")));
        view.state.borrow_mut().predict(7, [2., 60.]);
        let captured = view.capture_list().expect("predicted frame");
        assert_eq!(captured.scrolls.get(&7), Some(&[2., 60.]));
        assert!(original.scrolls.is_empty());
        view.note_document(2);
        assert!(view.capture_list().is_none());
        assert!(view.list().is_some());
        view.show(list(6));
        assert!(view.capture_list().is_none());
        view.state.borrow_mut().picking = true;
        assert!(view.read_handle().pointer_blocked());
    }

    #[test]
    fn capture_reads_live_video_without_consuming_the_image() {
        use verve_page::VideoFrame;
        let mut view = DomView::new(None);
        let video = Arc::new(VideoFrame {
            seq: 8,
            width: 1,
            height: 1,
            pixels: Arc::new(vec![10, 20, 30, 255]),
        });
        let table = VideoFrameTable::new(HashMap::from([(1, video)]));
        assert!(view.show_live_videos(table, &[]));
        for _ in 0..2 {
            let table = view.videos();
            let frame = table.get(1).expect("current frame");
            assert_eq!(frame.seq, 8);
            assert_eq!(frame.pixels.as_slice(), &[10, 20, 30, 255]);
        }
        assert!(view.show_live_videos(VideoFrameTable::default(), &[1]));
        assert!(view.videos().is_empty());
    }

    #[test]
    fn capture_video_switches_generations_regardless_of_delivery_order() {
        let mut view = DomView::new(None);
        let table = |value| {
            let frame = Arc::new(verve_page::VideoFrame {
                seq: 1,
                width: 1,
                height: 1,
                pixels: Arc::new(vec![value, 0, 0, 255]),
            });
            VideoFrameTable::new(HashMap::from([(9, frame)]))
        };
        view.show(list(1));
        assert!(view.show_live_videos(table(1), &[]));
        view.note_document(2);
        assert!(view.waiting_for_document());
        assert_eq!(view.videos().get(9).expect("old frame").pixels[0], 1);
        view.show(list(2));
        assert!(!view.waiting_for_document());
        assert!(view.videos().is_empty());
        assert!(view.show_live_videos(table(2), &[]));
        view.note_document(3);
        assert!(view.show_live_videos(table(3), &[]));
        view.show(list(3));
        assert_eq!(view.videos().get(9).expect("new live frame").pixels[0], 3);
        view.note_document(4);
        assert!(view.show_videos(Arc::new(table(4))));
        view.show(list(4));
        assert_eq!(view.videos().get(9).expect("new page frame").pixels[0], 4);
        view.note_document(5);
        assert!(view.show_videos(Arc::new(table(5))));
        view.show(list(5));
        assert_eq!(view.videos().get(9).expect("same sequence").pixels[0], 5);
    }

    #[test]
    fn a_list_replaces_the_one_before_it_and_the_same_list_changes_nothing() {
        let mut view = DomView::new(None);
        assert_eq!(view.show(list(1)), Shown::New);
        assert_eq!(view.show(list(1)), Shown::Unchanged);
        assert_eq!(view.show(list(2)), Shown::New);
        assert_eq!(view.list().map(|list| list.revision), Some(2));
    }

    #[test]
    fn a_new_document_clears_what_was_typed_for_the_old_one_and_says_so() {
        let mut view = DomView::new(None);
        view.note_document(1);
        *view.state.borrow().echo.borrow_mut() = Echo::seeded(3, 5);
        let stamp = view.state.borrow().echo_stamp.get();
        // The same document again keeps it; another one drops it and the window is drawn again.
        assert!(!view.note_document(1));
        assert!(view.state.borrow().echo.borrow().active());
        assert!(view.note_document(2));
        assert!(!view.state.borrow().echo.borrow().active());
        assert!(view.state.borrow().echo_stamp.get() > stamp);
    }

    #[test]
    fn every_list_that_arrives_ends_the_prediction() {
        let mut view = DomView::new(None);
        view.show(list(1));
        view.state.borrow_mut().predict(7, [0., 40.]);
        // The renderer prevented the wheel and published the list it had: the view is not left
        // scrolled by a prediction nobody confirmed.
        assert_eq!(view.show(list(1)), Shown::Redraw);
        assert!(view.state.borrow().predicted.is_empty());
        view.state.borrow_mut().predict(7, [0., 40.]);
        assert_eq!(view.show(list(2)), Shown::New);
        assert!(view.state.borrow().predicted.is_empty());
    }

    /// A mouse wheel's notch is predicted along the renderer's curve; once the page has run the
    /// wheel, a container the renderer does not ease (a prevented wheel) ends it, and one it does
    /// not.
    #[test]
    fn a_glide_follows_its_curve_and_ends_when_the_renderer_does_not_ease_the_container() {
        use std::time::{Duration, Instant};
        let mut view = DomView::new(None);
        view.show(list(1));
        let t0 = Instant::now();
        let mut state = view.state.borrow_mut();
        state.glide(7, [0., 100.], t0);
        assert!(state.step_glides(t0 + Duration::from_millis(80)));
        let y = state.predicted[&7][1];
        assert!(y > 10. && y < 90., "{y}");
        assert!(!state.step_glides(t0 + Duration::from_secs(1)));
        assert_eq!(state.predicted[&7], [0., 100.]);
        // Two wheels: the page has not run them yet, then it has and eases the first container.
        state.glide(7, [0., 50.], t0);
        state.glide(8, [0., 50.], t0);
        (state.predicted_job, state.applied) = (3, 2);
        state.hear_glides(&[]);
        assert_eq!(state.glides.nodes().count(), 2);
        state.applied = 3;
        state.hear_glides(&[7]);
        assert_eq!(state.glides.nodes().collect::<Vec<_>>(), [7]);
    }

    #[test]
    fn the_plan_is_made_again_only_when_the_list_or_the_prediction_changed() {
        let mut view = DomView::new(None);
        view.show(list(1));
        let first = view.state.borrow_mut().plan().expect("a plan");
        let again = view.state.borrow_mut().plan().expect("a plan");
        assert!(Rc::ptr_eq(&first, &again));
        view.state.borrow_mut().predict(7, [0., 40.]);
        let moved = view.state.borrow_mut().plan().expect("a plan");
        assert!(!Rc::ptr_eq(&first, &moved));
    }

    #[test]
    fn sticky_scrolls_clears_shell_prediction_and_glides_even_before_predicted_job_lands() {
        let mut view = DomView::new(None);
        view.show(list(1));
        let t0 = std::time::Instant::now();
        {
            let mut state = view.state.borrow_mut();
            state.glide(7, [0., 120.], t0);
            state.predict(7, [0., 60.]);
            state.predicted_job = 10;
            state.applied = 5;
        }
        let sticky_list = Arc::new(DisplayList {
            revision: 2,
            sticky_scrolls: Arc::new(vec![7]),
            ..DisplayList::default()
        });
        assert_eq!(view.show(sticky_list), Shown::New);
        let state = view.state.borrow();
        assert!(!state.predicted.contains_key(&7));
        assert!(state.glides.is_empty());
    }

    #[test]
    fn show_images_and_show_videos_detect_updates_and_dedup_identical_tables() {
        let mut view = DomView::new(Some(white()));
        assert_eq!(view.background(), Some(white()));
        assert_eq!(view.page_background(), Some(white()));
        view.bare_until_shown();
        assert_eq!(view.page_background(), None);
        view.set_background(None);
        assert_eq!(view.background(), None);

        let initial_imgs = view.images();
        assert!(!view.show_images(Arc::clone(&initial_imgs)));

        let next_imgs = Arc::new(ImageTable::default());
        assert!(view.show_images(Arc::clone(&next_imgs)));
        assert!(!view.show_images(Arc::clone(&next_imgs)));
        assert!(Arc::ptr_eq(&view.images(), &next_imgs));

        let videos = VideoFrameTable::new(HashMap::from([(
            42,
            Arc::new(verve_page::VideoFrame {
                width: 2,
                height: 2,
                pixels: Arc::new(vec![0u8; 16]),
                seq: 1,
            }),
        )]));
        let videos_arc = Arc::new(videos);
        assert!(view.show_videos(Arc::clone(&videos_arc)));
        assert!(!view.show_videos(Arc::clone(&videos_arc)));
    }

    #[test]
    fn ack_frame_clears_applied_predictions_and_restarted_isolate_resets_glides() {
        use std::time::Instant;

        let mut view = DomView::new(None);
        view.show(list(1));
        {
            let mut state = view.state.borrow_mut();
            state.predict(9, [0., 50.]);
            state.glide(9, [0., 120.], Instant::now());
            state.predicted_job = 5;
            state.applied = 4;
        }

        // Before predicted_job completes, prediction and glide stay active.
        assert!(!view.ack_frame(4, &[]));
        assert!(view.state.borrow().predicted.contains_key(&9));
        assert_eq!(view.state.borrow().glides.nodes().count(), 1);

        // Once applied catches up, prediction clears and unconfirmed glides drop.
        assert!(view.ack_frame(5, &[]));
        assert!(view.state.borrow().predicted.is_empty());
        assert!(view.state.borrow().glides.is_empty());

        // Lower `applied` signals isolate restart and clears any in-flight echo/glides.
        {
            let mut state = view.state.borrow_mut();
            state.glide(11, [0., 80.], Instant::now());
            *state.echo.borrow_mut() = Echo::seeded(2, 6);
        }
        assert!(view.ack_frame(1, &[11]));
        let state = view.state.borrow();
        assert_eq!(state.predicted_job, 0);
        assert!(state.glides.is_empty());
        assert!(!state.echo.borrow().active());
    }

    #[test]
    fn read_handle_hit_tests_with_predicted_scroll_and_app_regions_update_drag_area() {
        use verve_layout::{Cursor, PaintItem};

        let mut view = DomView::new(None);
        let dl = Arc::new(DisplayList {
            revision: 3,
            items: vec![
                PaintItem::PushScroll { node: 10 },
                PaintItem::Hitbox {
                    node: 20,
                    bounds: Rect::new(0., 100., 50., 20.),
                    cursor: Cursor::Pointer,
                    app_region: None,
                },
                PaintItem::PopScroll,
            ]
            .into(),
            ..DisplayList::default()
        });
        assert_eq!(view.show(dl), Shown::New);

        let handle = view.read_handle();
        assert_eq!(handle.list().map(|l| l.revision), Some(3));
        assert_eq!(handle.hit_test(10., 105.), Some(20));
        assert_eq!(handle.hit_test(10., 5.), None);

        // Predicted scroll of +100px moves node 20 into y=[0..20].
        view.state.borrow_mut().predict(10, [0., 100.]);
        assert_eq!(handle.hit_test(10., 5.), Some(20));

        // set_app_regions updates cached drag_area on DomState.
        view.set_app_regions(vec![
            AppRegion {
                rect: Rect::new(0., 0., 200., 30.),
                drag: true,
            },
            AppRegion {
                rect: Rect::new(160., 0., 40., 30.),
                drag: false,
            },
        ]);
        assert_eq!(
            view.state.borrow().drag_area,
            vec![Rect::new(0., 0., 160., 30.)]
        );
    }
}

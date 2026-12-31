//! The shell: what the main process asks of the OS thread, and the windows that answer.
//!
//! A message is applied on the OS thread that received it and never blocks. The two that take a
//! round trip (a close a page may cancel, an app that is quitting) are asked of the main process
//! and answered by a message of their own, so no thread here ever waits for JavaScript. Window
//! management is [`window`](crate::window)'s and the system's [`platform`](crate::platform);
//! this only says which window a message is for.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use gpui::AsyncApp;
use verve_electron::Hub;
use verve_electron::hub::{CaptureRect, CaptureReply, MAX_CAPTURES};
use verve_electron::ids::{ContentsId, WindowId};
use verve_electron::msg::{AppEvent, FromShell, ToRendererInput, ToShell, WindowOp};
use verve_electron::{NativeImage, Representation};

use crate::capture::Capture;
use crate::dialog;
use crate::inspector::model::Highlight;
use crate::inspector::overlay::PickEvent;
use crate::inspector::windows::{self as inspector_windows, Inspectors};
use crate::native::{self, Native};
use crate::platform;
use crate::report::{Resume, ResumeFrame};
use crate::window::{self, Opening, Window};
use verve_webview::AppRegion;

pub(crate) struct PageCapture {
    contents: ContentsId,
    generation: u64,
    rect: Option<CaptureRect>,
    reply: CaptureReply,
}

struct WaitingCapture {
    request: PageCapture,
    frame: ResumeFrame,
    _timeout: gpui::Task<()>,
}

/// What lands in the shell's queue.
pub(crate) enum Item {
    /// The main process asked for something.
    Msg(ToShell),
    /// The system theme is dark (`true`) or light.
    Theme(bool),
    /// The displays changed.
    Displays,
    /// The system destroyed the window; its entry goes, and the main process has been told.
    Gone(WindowId),
    /// P30 laid out a page that has `-webkit-app-region` boxes.
    Regions(WindowId, Vec<AppRegion>),
    /// The inspector of this page points at a node: its window draws the box over the page.
    Highlight(ContentsId, Option<Highlight>),
    /// The inspector of this page starts or stops picking a node with the pointer.
    Picking(ContentsId, bool),
    /// The pointer did something over the page that is being picked from.
    Picked(ContentsId, PickEvent),
    /// A person closed this inspector window (its number) of this page.
    InspectorGone(ContentsId, u64),
    /// `webContents.capturePage([rect])`: rasterize the page's display list on the OS thread.
    CapturePage {
        contents: ContentsId,
        rect: Option<CaptureRect>,
        reply: std::sync::mpsc::SyncSender<Option<NativeImage>>,
    },
    CaptureAsync(PageCapture),
    /// A menu item was chosen, a tray icon touched or a global hotkey pressed.
    #[cfg(any(windows, target_os = "macos"))]
    Native(native::Event),
}

/// The queue, shared by the Hub's threads that fill it and the OS thread that empties it.
#[derive(Clone, Default)]
pub(crate) struct Messages(Arc<Mutex<Vec<Item>>>);

impl Messages {
    fn push(&self, item: Item) {
        self.lock().push(item);
    }

    fn take(&self) -> Vec<Item> {
        std::mem::take(&mut self.lock())
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Item>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The shell's queue with the wake that tells its OS thread to look.
#[derive(Clone)]
pub(crate) struct Inbox {
    messages: Messages,
    wake: async_channel::Sender<()>,
    /// The menus the main process sent, which a key is looked up in.
    book: native::Book,
}

impl Inbox {
    pub fn new(wake: async_channel::Sender<()>) -> Self {
        Self {
            messages: Messages::default(),
            wake,
            book: native::Book::default(),
        }
    }

    /// The menus the main process sent.
    pub fn book(&self) -> native::Book {
        native::Book::clone(&self.book)
    }

    /// Queues `msg` without waking the shell: the Hub wakes it after a send.
    pub fn queue(&self, msg: ToShell) {
        self.messages.push(Item::Msg(msg));
    }

    /// Queues `item` and wakes the shell. One pending wake is all it needs: it takes everything
    /// queued when it runs, so a wake that finds the slot full has been coalesced into the one
    /// waiting.
    pub fn push_item(&self, item: Item) {
        self.messages.push(item);
        self.wake();
    }

    pub fn capture(
        &self,
        contents: ContentsId,
        generation: u64,
        rect: Option<CaptureRect>,
        reply: CaptureReply,
    ) {
        if !self.wake.is_closed() {
            self.push_item(Item::CaptureAsync(PageCapture {
                contents,
                generation,
                rect,
                reply,
            }));
        }
    }

    /// Queues `msg` and wakes the shell.
    pub fn push(&self, msg: ToShell) {
        self.push_item(Item::Msg(msg));
    }

    pub fn wake(&self) {
        let _ = self.wake.try_send(());
    }
}

/// The shell, as the OS thread keeps it.
pub(crate) struct Shell {
    hub: Arc<Hub>,
    inbox: Inbox,
    messages: Messages,
    /// Each window the shell has open.
    windows: BTreeMap<WindowId, Window>,
    /// Whether the system theme is dark, as the pages were last told.
    dark: Option<bool>,
    /// Menus, tray icons and global hotkeys.
    native: Native,
    /// The screenshot `--screenshot` asked for, until it is taken.
    capture: Option<Capture>,
    waiting: Vec<WaitingCapture>,
    raster: Option<async_channel::Sender<(PageCapture, window::Look)>>,
    /// The inspector windows (P43).
    inspectors: Inspectors,
    /// The clipboard when the shell must not touch the desktop's (`VERVE_NO_SYSTEM_DIALOGS`):
    /// what the pages copied, in memory, as the headless shell keeps it.
    held: verve_dom::ClipboardData,
    /// What macOS keeps of the app as a whole.
    #[cfg(target_os = "macos")]
    app: platform::macos_app::AppState,
}

impl Shell {
    /// A shell for the app `hub` routes, taking its messages from `inbox`.
    pub fn new(hub: Arc<Hub>, inbox: Inbox) -> Self {
        let messages = inbox.messages.clone();
        Self {
            hub,
            native: Native::new(&inbox),
            inbox,
            messages,
            windows: BTreeMap::new(),
            dark: None,
            capture: None,
            waiting: Vec::new(),
            raster: None,
            inspectors: Inspectors::new(),
            held: verve_dom::ClipboardData::default(),
            #[cfg(target_os = "macos")]
            app: platform::macos_app::AppState::default(),
        }
    }

    /// Takes a picture of the first window's page once it has settled, then ends the app.
    pub fn capture(&mut self, capture: Capture) {
        self.capture = Some(capture);
    }

    /// Does what the main process asked since the last wake, hands each window what its page
    /// published, and ends the app when the main process says it is ending.
    pub async fn process(&mut self, cx: &mut AsyncApp) {
        let _timed =
            verve_webview::frame_stats::Timer::start(verve_webview::frame_stats::Busy::Pump);
        let items = self.messages.take();
        let order = std::sync::atomic::Ordering::Relaxed;
        verve_electron::memtrace::SHELL_ITEMS.fetch_add(items.len() as u64, order);
        verve_electron::memtrace::SHELL_PROCESSES.fetch_add(1, order);
        for item in items {
            self.apply(item, cx).await;
        }
        self.draw(cx);
        self.finish_captures(cx);
        self.inspectors.pump(cx);
        if let Some(capture) = &mut self.capture
            && capture.poll(self.windows.values().next(), cx)
        {
            self.capture = None;
            cx.update(|cx| platform::quit(cx));
        }
        if self.hub.exit_code().is_some() {
            self.native.release();
            cx.update(|cx| platform::quit(cx));
        }
    }

    async fn apply(&mut self, item: Item, cx: &mut AsyncApp) {
        match item {
            Item::Msg(msg) => self.message(msg, cx).await,
            Item::Theme(dark) => self.theme(dark),
            // The system destroyed it: letting go of what it held (a modal block) and of GPUI's
            // window is `destroy`'s, and saying `Closed` again is a no-op.
            Item::Gone(id) => self.destroy(id, cx),
            Item::Displays => self
                .hub
                .from_shell(FromShell::Displays(cx.update(|cx| platform::displays(cx)))),
            Item::Regions(id, regions) => {
                if let Some(window) = self.windows.get(&id) {
                    window.set_app_regions(regions, cx);
                }
            }
            Item::Highlight(contents, highlight) => {
                let overlay = highlight.map(crate::inspector::overlay::highlight_overlay);
                let windows = &self.windows;
                inspector_windows::on_page_window(windows, contents, cx, move |view| {
                    view.set_highlight_overlay(overlay);
                });
            }
            Item::Picking(contents, on) => {
                let picker = on.then(|| {
                    crate::inspector::overlay::pick_overlay(inspector_windows::picker(
                        &self.inbox,
                        contents,
                    ))
                });
                let windows = &self.windows;
                inspector_windows::on_page_window(windows, contents, cx, move |view| {
                    view.set_picker_overlay(picker);
                });
            }
            Item::Picked(contents, event) => self.inspectors.picked(contents, event, cx),
            Item::InspectorGone(contents, serial) => {
                if self.inspectors.gone(contents, serial, &self.hub) {
                    inspector_windows::clear_overlay(&self.windows, contents, cx);
                }
            }
            Item::CapturePage {
                contents,
                rect,
                reply,
            } => {
                let image = self.capture_page(contents, rect, cx);
                let _ = reply.send(image);
            }
            Item::CaptureAsync(request) => self.begin_capture(request, cx),
            #[cfg(any(windows, target_os = "macos"))]
            Item::Native(event) => self.native.heard(event, &self.hub),
        }
    }

    async fn message(&mut self, msg: ToShell, cx: &mut AsyncApp) {
        match msg {
            ToShell::CreateWindow {
                window,
                contents,
                options,
            } => self.create(window, contents, &options, cx).await,
            ToShell::Window { window, op } => self.window_op(window, op, cx),
            ToShell::Menu(op) => self.native.op(&op, &self.windows, &self.hub),
            ToShell::ErrorBox { title, content } => {
                dialog::error_box(&title, &content, self.windows.values().next(), cx);
            }
            ToShell::Dialog {
                call,
                parent,
                spec,
                reply,
            } => {
                let window = match parent {
                    Some(id) => self.windows.get(&id),
                    None => self.windows.values().next(),
                };
                if parent.is_some() && window.is_none() {
                    dialog::closed(&self.hub, call, reply);
                } else {
                    dialog::show(&self.hub, call, window, spec, reply, cx);
                }
            }
            // The frames follow the system's theme until P34 draws them by the source.
            ToShell::SetThemeSource(_) => {}
            ToShell::Inspector {
                contents,
                open: true,
            } => {
                self.inspectors
                    .open(contents, &self.hub, &self.inbox, cx)
                    .await;
            }
            ToShell::Inspector {
                contents,
                open: false,
            } => {
                self.inspectors.close(contents, &self.hub, cx);
                inspector_windows::clear_overlay(&self.windows, contents, cx);
            }
            ToShell::InspectorReply {
                contents,
                call,
                text,
                is_error,
            } => self.inspectors.reply(contents, (call, text, is_error), cx),
            ToShell::WriteClipboard { text, html, custom } => {
                self.write_clipboard(text, html, &custom, cx);
            }
            ToShell::ReadClipboard { contents, call } => self.read_clipboard(contents, call, cx),
            #[cfg(target_os = "macos")]
            ToShell::App(op) if native::touches_desktop() => self.app.apply(op),
            ToShell::App(_) => {}
            ToShell::Quit { .. } => {
                self.native.release();
                cx.update(|cx| platform::quit(cx));
            }
        }
    }

    /// Opens a window; one that cannot open is a window that closed, to the app's script.
    /// A page's copy or cut. The system clipboard only when the shell touches the desktop; in tests,
    /// a clipboard of its own, as the headless shell keeps.
    fn write_clipboard(
        &mut self,
        text: Option<String>,
        html: Option<String>,
        custom: &[(String, Vec<u8>)],
        cx: &mut AsyncApp,
    ) {
        let image = custom.iter().find(|(kind, _)| kind == "image/png");
        let data = verve_dom::ClipboardData {
            text,
            html,
            files: Vec::new(),
            image_png: image.map(|(_, bytes)| bytes.clone()),
        };
        if native::touches_desktop() {
            cx.update(|cx| verve_webview::clipboard::write(&data, cx));
        } else {
            self.held = data;
        }
    }

    /// Answers a page's clipboard read, from where [`Shell::write_clipboard`] writes.
    fn read_clipboard(&self, contents: ContentsId, call: u64, cx: &mut AsyncApp) {
        let data = if native::touches_desktop() {
            cx.update(|cx| verve_webview::clipboard::read(cx))
        } else {
            self.held.clone()
        };
        let input = ToRendererInput::ClipboardContents { call, data };
        self.hub.input(contents, input);
    }

    async fn create(
        &mut self,
        id: WindowId,
        contents: verve_electron::ids::ContentsId,
        options: &verve_electron::msg::WindowOptions,
        cx: &mut AsyncApp,
    ) {
        verve_electron::trace::mark(verve_electron::trace::Point::ShellCreateWindow);
        let owner = options.parent.and_then(|parent| self.windows.get(&parent));
        let opening = Opening {
            hub: &self.hub,
            inbox: &self.inbox,
            id,
            contents,
            options,
            owner,
        };
        let opened = match window::primary(cx) {
            Some(display) => window::open(opening, &display, cx).await,
            None => {
                verve_electron::log::stderr_line(format_args!(
                    "electron: no window for {id}: the system has no display"
                ));
                None
            }
        };
        match opened {
            Some(window) => {
                // Pull any display list the renderer already published while the window/GPU was
                // being created, so `ShowWindow`'s first paint draws the real page instead of a
                // blank frame.
                draw_window(&self.hub, &mut self.inspectors, &window, cx);
                window.start(options, cx);
                self.windows.insert(id, window);
            }
            None => self.hub.from_shell(FromShell::Window {
                window: id,
                event: verve_electron::msg::WindowEvent::Closed,
            }),
        }
    }

    fn window_op(&mut self, id: WindowId, op: WindowOp, cx: &mut AsyncApp) {
        let Some(window) = self.windows.get(&id) else {
            return;
        };
        match op {
            // Asked of the page, as a person's click is.
            WindowOp::Close => window.ask_to_close(),
            WindowOp::CloseAnswer { prevented } => {
                window.answered();
                if !prevented {
                    self.destroy(id, cx);
                }
            }
            WindowOp::Destroy => self.destroy(id, cx),
            WindowOp::SetParent(parent) => {
                let parent = parent.and_then(|id| Some((id, self.windows.get(&id)?)));
                window.set_parent(parent);
            }
            op => window.apply(op, cx),
        }
    }

    /// The window goes, and the main process is told once. Its children go first: the system
    /// would take them with it without a word.
    fn destroy(&mut self, id: WindowId, cx: &mut AsyncApp) {
        let children: Vec<_> = (self.windows.iter())
            .filter(|(_, window)| window.parent.get() == Some(id))
            .map(|(child, _)| *child)
            .collect();
        for child in children {
            self.destroy(child, cx);
        }
        if let Some(window) = self.windows.remove(&id) {
            let contents = window.contents;
            window.destroy(cx);
            self.inspectors.close_with_page(contents, &self.hub, cx);
        }
    }

    /// The system theme changed: the app and every page are told, once.
    fn theme(&mut self, dark: bool) {
        if self.dark.replace(dark) == Some(dark) {
            return;
        }
        self.hub
            .from_shell(FromShell::App(AppEvent::ThemeChanged { dark }));
        for window in self.windows.values() {
            self.hub
                .input(window.contents, ToRendererInput::ColorScheme { dark });
        }
    }

    /// Hands each window what its page published since the last turn.
    fn draw(&mut self, cx: &mut AsyncApp) {
        verve_electron::memtrace::SHELL_DRAWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for window in self.windows.values() {
            draw_window(&self.hub, &mut self.inspectors, window, cx);
        }
    }

    fn begin_capture(&mut self, request: PageCapture, cx: &mut AsyncApp) {
        let Some(window) = self
            .windows
            .values()
            .find(|w| w.contents == request.contents)
        else {
            return;
        };
        if self.hub.page_generation(request.contents) != request.generation {
            return;
        }
        draw_window(&self.hub, &mut self.inspectors, window, cx);
        let now = Instant::now();
        if let Some(frame) = window.resume().waiting(request.generation, now) {
            // 正常情况由下一次窗口更新唤醒。只有等不到帧才需额外唤醒一次。
            let wake = self.inbox.wake.clone();
            let timer = cx.background_executor().timer(frame.deadline - now);
            let timeout = cx.spawn(async move |_| {
                timer.await;
                let _ = wake.try_send(());
            });
            self.waiting.push(WaitingCapture {
                request,
                frame,
                _timeout: timeout,
            });
        } else if let Some(look) = window.look(cx) {
            self.rasterize(request, look, cx);
        }
    }

    fn finish_captures(&mut self, cx: &mut AsyncApp) {
        let mut i = 0;
        while i < self.waiting.len() {
            let pending = &self.waiting[i];
            let contents = pending.request.contents;
            let window = self.windows.values().find(|w| w.contents == contents);
            let state = window.map(Window::resume).unwrap_or_default();
            let generation = self.hub.page_generation(contents);
            if state.waiting(generation, Instant::now()) == Some(pending.frame) {
                i += 1;
                continue;
            }
            let pending = self.waiting.remove(i);
            // 关闭、跨文档、再隐藏或超时均丢弃应答句柄，结算为空图。
            if state == Resume::Ready(pending.frame)
                && generation == pending.request.generation
                && let Some(look) = window.and_then(|w| w.look(cx))
            {
                self.rasterize(pending.request, look, cx);
            }
        }
    }

    fn rasterize(&mut self, request: PageCapture, look: window::Look, cx: &AsyncApp) {
        if self.hub.page_generation(request.contents) != request.generation {
            return;
        }
        let jobs = self.raster.get_or_insert_with(|| {
            let (tx, rx) = async_channel::bounded::<(PageCapture, window::Look)>(MAX_CAPTURES);
            let hub = Arc::downgrade(&self.hub);
            // 后台串行生成像素，最多同时分配一个全尺寸绘制缓冲。
            cx.background_executor()
                .spawn(async move {
                    while let Ok((request, look)) = rx.recv().await {
                        if hub.upgrade().is_some_and(|app| {
                            app.page_generation(request.contents) == request.generation
                        }) {
                            request.reply.send(render_capture(look, request.rect));
                        }
                    }
                })
                .detach();
            tx
        });
        let _ = jobs.try_send((request, look));
    }

    /// Rasterizes page `contents` offline into a [`NativeImage`], optionally cropped to `rect`.
    fn capture_page(
        &mut self,
        contents: ContentsId,
        rect: Option<CaptureRect>,
        cx: &mut AsyncApp,
    ) -> Option<NativeImage> {
        let window = self.windows.values().find(|w| w.contents == contents)?;
        // 先取目标窗口刚发布的帧。其他窗口仍由 process 在本轮末统一刷新。
        draw_window(&self.hub, &mut self.inspectors, window, cx);
        render_capture(window.look(cx)?, rect)
    }
}

fn render_capture(
    (list, viewport, background, images): window::Look,
    rect: Option<CaptureRect>,
) -> Option<NativeImage> {
    let size = (
        viewport.0.round().max(1.0) as u32,
        viewport.1.round().max(1.0) as u32,
    );
    let color = background.map(|c| [c.r, c.g, c.b, c.a]);
    let pixmap = crate::screenshot::render_with(&list, &images, size, color, &|_| None)?;
    let (width, height) = (pixmap.width(), pixmap.height());
    Some(captured_image(pixmap.take(), width, height, rect))
}

/// 先绘制完整视口以保留遮罩和滤镜的邻域，再在原像素缓冲中压紧截图区域。
/// 这里固定为 1 倍图，避免对整帧去预乘、构造 NativeImage 后再复制整帧裁剪。
fn captured_image(
    mut pixels: Vec<u8>,
    width: u32,
    height: u32,
    rect: Option<CaptureRect>,
) -> NativeImage {
    let (width, height) = if let Some(r) = rect {
        let w = r.width.min(width.saturating_sub(r.x));
        let h = r.height.min(height.saturating_sub(r.y));
        if w == 0 || h == 0 {
            return NativeImage::empty();
        }
        // 输入来自已成功分配的连续 RGBA8 Pixmap，目标行永远不在源行之后。
        let stride = width as usize * 4;
        let bytes = w as usize * 4;
        let start = r.y as usize * stride + r.x as usize * 4;
        let len = bytes * h as usize;
        if stride == bytes {
            if start != 0 {
                pixels.copy_within(start..start + len, 0);
            }
        } else {
            for row in 0..h as usize {
                let src = start + row * stride;
                pixels.copy_within(src..src + bytes, row * bytes);
            }
        }
        pixels.truncate(len);
        (w, h)
    } else {
        (width, height)
    };
    verve_dom::canvas::unpremultiply(&mut pixels);
    NativeImage::from_rep(Representation {
        scale: 1.0,
        width,
        height,
        rgba: pixels.into(),
    })
}

fn draw_window(hub: &Arc<Hub>, inspectors: &mut Inspectors, window: &Window, cx: &mut AsyncApp) {
    verve_electron::trace::mark(verve_electron::trace::Point::ShellDraw);
    // The document the view is of: read before the view is taken, so a view of the old
    // document is never tagged with the new one's number.
    let generation = hub.page_generation(window.contents);
    let Some(view) = hub.renderer_view(window.contents) else {
        return;
    };
    verve_electron::trace::mark(verve_electron::trace::Point::ShellView);
    if view.wants_frame {
        let throttled = hub
            .preferences_of(window.contents)
            .is_none_or(|prefs| prefs.background_throttling);
        window.ask_frame(throttled, cx);
    }
    window.show_frame(generation, &view, cx);
    inspectors.page(
        window.contents,
        generation,
        view.update,
        view.display_list,
        cx,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_regions_match_native_crop_including_alpha_and_overlapping_rows() {
        let pixels: Vec<_> = (0u8..20)
            .flat_map(|i| match i % 3 {
                0 => [i, 0, 4, 255],
                1 => [i, 2, 18, 121],
                _ => [0; 4],
            })
            .collect();
        let full = captured_image(pixels.clone(), 5, 4, None);
        for (x, y, width, height) in [
            (0, 0, 5, 4),
            (1, 0, 4, 4),
            (0, 1, 5, 2),
            (2, 1, 1, 3),
            (4, 3, u32::MAX, u32::MAX),
            (u32::MAX, 0, 2, 1),
            (0, 4, 5, 4),
            (1, 1, 0, 3),
        ] {
            let rect = CaptureRect {
                x,
                y,
                width,
                height,
            };
            let result = captured_image(pixels.clone(), 5, 4, Some(rect));
            assert_eq!(result, full.crop(x, y, width, height), "{rect:?}");
        }
    }
}

//! One window of the app: the GPUI window, the system window under it, and what each reports.
//!
//! GPUI makes the window; [`platform`] does to it what Electron's windows are asked and GPUI's
//! are not; [`Reporter`] tells the main process what became of it. A window is made hidden and
//! shown by [`open`] once it has its frame, place and limits, so it never appears in any other.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AppContext as _, AsyncApp, Bounds, PromptButton, PromptLevel, Rgba, TitlebarOptions,
    WindowAppearance, WindowBackgroundAppearance, WindowBounds, WindowOptions as GpuiOptions,
    point, px, rgba, size,
};
use verve_electron::Hub;
use verve_electron::ids::{ContentsId, WindowId};
use verve_electron::msg::{
    Display, FromShell, PageEvent, Rect, TitleBarStyle, ToRendererInput, ToShell, WindowEvent,
    WindowOp, WindowOptions,
};
use verve_layout::{DisplayList, ImageTable};
use verve_page::{HoverNotice, VideoFrameTable};
use verve_webview::{AppRegion, DomView, GpuiMeasurer, Shown, regions_of, white};

#[cfg(feature = "browser-components")]
use crate::components::{ChromeRoot, PageHandle};
use crate::drag_areas::DragAreas;
use crate::platform::{self, Native, Target};
use crate::report::{KeyRoute, Reporter};
use crate::shell::{Inbox, Item};

#[cfg(not(feature = "browser-components"))]
type PageHandle = gpui::WindowHandle<DomView>;

/// How long the main process may take to answer a close before a second try closes the window
/// without it: the page is not responding.
const UNRESPONSIVE: Duration = Duration::from_secs(5);

/// The period of the frames sent to a page whose window GPUI does not draw: 60 Hz, as Chromium
/// runs a page it paints without a display.
const FRAME_PERIOD: Duration = Duration::from_micros(16_667);

/// How long a never-shown window's page runs at 60 Hz before it drops to once a second: Electron
/// 39.8.10 ran 3 frames in the 300 ms after the load, then one a second.
const FIRST_PAINT: Duration = Duration::from_millis(300);

/// What a window draws: its display list, the size its page was drawn at, the color under it, and
/// the pictures the page has decoded.
pub type Look = (Arc<DisplayList>, (f32, f32), Option<Rgba>, Arc<ImageTable>);

/// A window the shell has open.
pub(crate) struct Window {
    handle: PageHandle,
    pub contents: ContentsId,
    /// The window this one is a child of: it goes when its parent does.
    pub parent: Option<WindowId>,
    /// Whether the system draws a frame: Electron shows no menu bar in a window without one.
    #[cfg(any(windows, target_os = "macos"))]
    pub framed: bool,
    native: Rc<Native>,
    reporter: Rc<Reporter>,
    asked: Rc<Cell<Option<Instant>>>,
    /// The regions the last display list had, to see when they change.
    listed: RefCell<Vec<AppRegion>>,
    frames: Rc<FrameRequests>,
    /// When the page first asked for a frame while the window was not drawn: Electron runs such a
    /// page at 60 Hz until its first paint, then once a second.
    undrawn_since: Cell<Option<Instant>>,
    /// When the next frame of an undrawn window is due: frames keep the display's pace by
    /// deadlines, not by a sleep after each, so the page's own time does not stretch the period.
    frame_due: Rc<Cell<Instant>>,
}

/// 隐藏时定时器可以连续送帧。GPUI 只需保留一个等待实际显示的回调，
/// 恢复时由它接手当前请求，不能让过期回调清掉更新的请求。
#[derive(Default)]
struct FrameRequests {
    latest: Cell<u64>,
    pending: Cell<Option<u64>>,
    queued: Cell<bool>,
}

impl FrameRequests {
    fn request(&self) -> Option<(u64, bool)> {
        if self.pending.get().is_some() {
            return None;
        }
        let token = self.latest.get().wrapping_add(1);
        self.latest.set(token);
        self.pending.set(Some(token));
        Some((token, !self.queued.replace(true)))
    }

    fn presented(&self) -> bool {
        self.queued.set(false);
        self.pending.take().is_some()
    }

    fn timed(&self, token: u64) -> bool {
        if self.pending.get() != Some(token) {
            return false;
        }
        self.pending.set(None);
        true
    }
}

/// What a window needs to be made.
pub(crate) struct Opening<'a> {
    pub hub: &'a Arc<Hub>,
    pub inbox: &'a Inbox,
    pub id: WindowId,
    pub contents: ContentsId,
    pub options: &'a WindowOptions,
    pub owner: Option<&'a Window>,
}

/// Whether the system draws a title bar on this window.
pub(crate) fn framed(options: &WindowOptions) -> bool {
    options.frame && options.title_bar_style == TitleBarStyle::Default
}

/// The color under a window's page: none for a transparent window, white unless it was given.
fn background(options: &WindowOptions) -> Option<Rgba> {
    let given = options.background_color.map(color_of);
    (!options.transparent).then(|| given.unwrap_or_else(white))
}

/// `[r, g, b, a]` as the color GPUI paints.
fn color_of([r, g, b, a]: [u8; 4]) -> Rgba {
    rgba(u32::from_be_bytes([r, g, b, a]))
}

/// Whether the system draws its windows dark.
fn is_dark(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

/// Where the window opens: where it was asked to be, else the middle of the work area (the whole
/// display for a full-screen window).
pub(crate) fn opening_bounds(options: &WindowOptions, display: &Display) -> Rect {
    let area = display.work_area;
    if options.fullscreen {
        return display.bounds;
    }
    Rect {
        x: options
            .x
            .unwrap_or(area.x + (area.width - options.width) / 2.),
        y: options
            .y
            .unwrap_or(area.y + (area.height - options.height) / 2.),
        width: options.width,
        height: options.height,
    }
}

/// GPUI's options for a window: the part of Electron's it has a field for, always hidden (the
/// platform layer shows it) and always a normal window (a modal one is the platform layer's).
pub(crate) fn gpui_options(options: &WindowOptions, bounds: Rect) -> GpuiOptions {
    let at = Bounds::new(
        point(px(bounds.x), px(bounds.y)),
        size(px(bounds.width), px(bounds.height)),
    );
    GpuiOptions {
        window_bounds: Some(WindowBounds::Windowed(at)),
        titlebar: Some(TitlebarOptions {
            title: Some(options.title.clone().into()),
            appears_transparent: !framed(options),
            traffic_light_position: (options.title_bar_style == TitleBarStyle::HiddenInset)
                .then(|| point(px(12.), px(12.))),
        }),
        show: false,
        focus: false,
        is_resizable: options.resizable,
        is_movable: options.movable,
        app_owns_titlebar_drag: cfg!(target_os = "macos"),
        is_minimizable: options.minimizable,
        window_background: if options.transparent {
            WindowBackgroundAppearance::Transparent
        } else {
            WindowBackgroundAppearance::Opaque
        },
        window_min_size: options
            .min_size
            .map(|(width, height)| size(px(width), px(height))),
        window_decorations: (!options.frame).then_some(gpui::WindowDecorations::Client),
        // No throttle: GPUI's "inactive" is a window that has no focus, and Chromium does not
        // throttle a visible one (60 Hz frames for a window shown with `showInactive()`). A
        // minimized or hidden window is not drawn at all, which is the page's background rule.
        inactive_frame_interval: None,
        ..Default::default()
    }
}

/// Opens the window `opening` asks for, hidden, gives it its frame, place and limits, then shows
/// it as `options.show` says. `None` when the system would not make one.
pub(crate) async fn open(
    opening: Opening<'_>,
    display: &Display,
    cx: &mut AsyncApp,
) -> Option<Window> {
    let Opening {
        hub,
        inbox,
        id,
        contents,
        options,
        owner,
    } = opening;
    let bounds = opening_bounds(options, display);
    let color = background(options);
    #[cfg(feature = "browser-components")]
    let (layout, events) = (options.browser_components.clone(), Arc::clone(hub));
    let opened = cx
        .open_window(gpui_options(options, bounds), move |_, cx| {
            let page = cx.new(|cx| {
                let mut view = DomView::new(color);
                view.attach(cx);
                view
            });
            #[cfg(feature = "browser-components")]
            let page = cx.new(|cx| {
                ChromeRoot::new(
                    page,
                    layout,
                    move |event| {
                        events.from_shell(FromShell::Window { window: id, event });
                    },
                    cx,
                )
            });
            page
        })
        .await;
    verve_electron::trace::mark(verve_electron::trace::Point::WindowOpened);
    let handle = match opened {
        Ok(handle) => handle,
        Err(error) => {
            verve_electron::log::stderr_line(format_args!("electron: no window for {id}: {error}"));
            return None;
        }
    };
    let target = handle.update(cx, |_, window, _| Target::of(window)).ok()?;
    let native = Native::attach(target, options, owner.map(|owner| &*owner.native), cx);
    native.place(bounds);
    verve_electron::trace::mark(verve_electron::trace::Point::WindowAttached);
    // 窗口本身持有回调，弱引用避免通过平台观察器延长原生窗口寿命。
    let target = Rc::downgrade(&native);
    let drag = DragAreas::new(move |area| {
        if let Some(native) = target.upgrade() {
            native.set_drag_area(area);
        }
    });
    let reporter = Reporter::new(Arc::clone(hub), id, contents, native.observe(), drag);
    #[cfg(feature = "browser-components")]
    let handle = {
        let handle = PageHandle(handle);
        handle.attach(Rc::clone(&reporter), cx).ok()?;
        handle
    };
    let asked = Rc::new(Cell::new(None));
    let window = Window {
        handle,
        contents,
        parent: options.parent,
        #[cfg(any(windows, target_os = "macos"))]
        framed: framed(options),
        native,
        reporter,
        asked,
        listed: RefCell::default(),
        frames: Rc::default(),
        undrawn_since: Cell::new(None),
        frame_due: Rc::new(Cell::new(Instant::now())),
    };
    window.guard(cx, options.closable, (hub, inbox), id);
    Some(window)
}

impl Window {
    /// Makes the user's close ask the main process, and the first frame report `FirstPaint`.
    fn guard(
        &self,
        cx: &mut AsyncApp,
        closable: bool,
        (hub, inbox): (&Arc<Hub>, &Inbox),
        id: WindowId,
    ) {
        let inbox_for_gone = inbox.clone();
        let (reporter, asked, inbox) = (
            Rc::clone(&self.reporter),
            Rc::clone(&self.asked),
            inbox.clone(),
        );
        let themed = inbox.clone();
        let (native, painted) = (Rc::clone(&self.native), Rc::clone(&self.reporter));
        let told = Rc::clone(&self.reporter);
        let route = KeyRoute::new(Arc::clone(hub), self.contents);
        let jobs = route.jobs();
        let told_jobs = Rc::clone(&jobs);
        let (seen, contents) = (Arc::clone(hub), self.contents);
        // An error is a window that is gone before it was set up, and it needs nothing then.
        let _ = self.handle.update(cx, move |view, window, cx| {
            let measurer = GpuiMeasurer::new(Arc::clone(cx.text_system()));
            view.set_echo(Arc::new(measurer), jobs);
            view.on_input(Rc::new(move |input| told_jobs.set(told.input(input))));
            view.on_keys(Rc::new(move |down, key| route.send(down, key)));
            view.on_hover(Rc::new(move |notice| {
                let event = match notice {
                    HoverNotice::CursorChanged(name) => PageEvent::CursorChanged(name),
                    HoverNotice::UpdateTargetUrl(url) => PageEvent::UpdateTargetUrl(url),
                };
                seen.from_shell(FromShell::Page { contents, event });
            }));
            // The page has the keyboard from the start; a click on it takes it back.
            if let Some(focus) = view.focus_handle() {
                window.focus(&focus, cx);
            }
            view.on_draw(Rc::new(move |window, popup| {
                verve_electron::trace::mark(verve_electron::trace::Point::FirstDraw);
                // A pop-up over a drag area is not part of it, while it is open.
                painted.drag.popup(popup);
                if let Some(look) = native.looked(window) {
                    painted.sync(look);
                }
                // The first frame of a shown window is looked for until it is found.
                if !painted.is_painted() && native.observe().visible {
                    painted.painted();
                }
            }));
            // A pop-up does not outlive the window's focus.
            cx.observe_window_activation(window, |view, window, cx| {
                if !window.is_window_active() && view.close_popup() {
                    cx.notify();
                }
            })
            .detach();
            window
                .observe_window_appearance(move |window, _| {
                    themed.push_item(Item::Theme(is_dark(window.appearance())));
                })
                .detach();
            // A person asking for the window to close is the page's to answer: the main process
            // asks it, and says back whether a listener kept the window open. One that has not
            // answered in a while is not answering: the next try closes the window.
            window.on_window_should_close(cx, move |_, _| {
                if closable {
                    user_closes(&asked, &reporter, &inbox, id);
                }
                false
            });
        });
        self.watch();
        // The system destroys a window by itself when GPUI's close callback cannot answer (the app
        // is borrowed or quitting) and when GPUI shuts down: the main process hears of it, and
        // the shell forgets the window.
        let (gone, inbox) = (Rc::clone(&self.reporter), inbox_for_gone.clone());
        let frames = Rc::clone(&self.frames);
        self.native.on_destroy(Rc::new(move || {
            frames.pending.set(None);
            gone.close();
            inbox.push_item(Item::Gone(id));
        }));
    }

    /// Looks at the window whenever the system says it changed.
    fn watch(&self) {
        let (native, reporter) = (Rc::downgrade(&self.native), Rc::clone(&self.reporter));
        self.native.watch(Rc::new(move || {
            if let Some(native) = native.upgrade() {
                reporter.sync(native.observe());
            }
        }));
    }

    /// The window is complete: it is shown and covers its display as the options say, and the page
    /// and the main process are told its handle.
    pub(crate) fn start(&self, options: &WindowOptions, cx: &mut AsyncApp) {
        if options.always_on_top || options.kiosk {
            self.native.set_always_on_top(true);
        }
        if options.fullscreen || options.kiosk {
            self.native.set_fullscreen(true);
        }
        if let Some(icon) = &options.icon {
            self.native.set_icon(icon);
        }
        if options.show {
            self.show_now(options.focusable, cx);
        }
        let first = self.native.observe();
        self.reporter.begin(first);
        self.reporter
            .say(WindowEvent::NativeHandle(self.native.handle()));
        let dark = cx.update(|cx| is_dark(cx.window_appearance()));
        self.reporter.input(ToRendererInput::ColorScheme { dark });
    }

    /// Does `op` to the window and tells what came of it. Closing is the shell's.
    pub fn apply(&self, op: WindowOp, cx: &mut AsyncApp) {
        let native = &self.native;
        match op {
            #[cfg(feature = "browser-components")]
            WindowOp::SetBrowserComponents(_)
            | WindowOp::SetBrowserCustomizing(_)
            | WindowOp::SetBrowserTabs(_)
            | WindowOp::SetBrowserPage(_) => self.handle.apply(op, cx),
            WindowOp::Show => self.show_now(true, cx),
            WindowOp::ShowInactive => self.show_now(false, cx),
            WindowOp::Hide => native.hide(),
            WindowOp::Focus => native.focus(),
            WindowOp::Blur => native.blur(),
            WindowOp::Minimize => native.minimize(),
            WindowOp::Maximize => native.maximize(),
            WindowOp::Restore => native.restore(),
            WindowOp::Unmaximize if native.observe().maximized => native.restore(),
            WindowOp::SetFullScreen(on) => native.set_fullscreen(on),
            WindowOp::SetBounds {
                x,
                y,
                width,
                height,
                ..
            } => native.place(merged(native.observe().bounds, x, y, width, height)),
            WindowOp::SetMinSize(width, height) => native.limit(Some((width, height)), None),
            WindowOp::SetMaxSize(width, height) => native.limit(None, Some((width, height))),
            WindowOp::Center => native.place(centred(native.observe().bounds, native.work_area())),
            WindowOp::SetTitle(title) => native.set_title(&title),
            WindowOp::SetResizable(resizable) => native.set_resizable(resizable),
            WindowOp::SetAlwaysOnTop(on) => native.set_always_on_top(on),
            WindowOp::SetBackgroundColor(color) => self.set_background(color, cx),
            WindowOp::SetProgressBar(progress) => native.set_progress(progress),
            WindowOp::SetIcon(path) => native.set_icon(&path),
            WindowOp::FlashFrame(on) => native.flash(on),
            WindowOp::SetOpacity(opacity) => native.set_opacity(opacity),
            WindowOp::SetSkipTaskbar(skip) => native.set_skip_taskbar(skip),
            WindowOp::SetIgnoreMouseEvents(ignore) => native.set_ignore_mouse(ignore),
            WindowOp::SetClosable(closable) => native.set_closable(closable),
            WindowOp::SetEnabled(enabled) => native.set_enabled(enabled),
            // P34: the platform layer acts on these; the main process remembers them and answers
            // for them meanwhile.
            WindowOp::SetMovable(_)
            | WindowOp::SetMinimizable(_)
            | WindowOp::SetMaximizable(_)
            | WindowOp::SetFocusable(_)
            | WindowOp::SetParent(_)
            | WindowOp::MoveTop => {}
            // Closing is the shell's.
            WindowOp::Close | WindowOp::CloseAnswer { .. } | WindowOp::Destroy => return,
            // `Unmaximize` of a window that is not maximized does nothing.
            WindowOp::Unmaximize => {}
            // 工作区的其他包可能单独启用 verve-electron 的可选消息。
            #[cfg(not(feature = "browser-components"))]
            #[allow(unreachable_patterns)]
            _ => {}
        }
        self.reporter.sync(native.observe());
    }

    /// The system's handle of the window: the `HWND`, or the `NSView` on macOS.
    #[cfg(any(windows, target_os = "macos"))]
    pub fn raw_handle(&self) -> isize {
        self.native.handle() as isize
    }

    /// Shows the window and asks for a frame, so that `FirstPaint` comes though no page changed.
    fn show_now(&self, activate: bool, cx: &mut AsyncApp) {
        let painted_before = self.reporter.is_painted();
        self.native.show(activate);
        verve_electron::trace::mark(verve_electron::trace::Point::NativeShown);
        // When `native.show` already completed the synchronous first paint with a preloaded
        // display list, skip the redundant `cx.notify()` that would immediately draw a second
        // identical startup frame.
        if painted_before || !self.reporter.is_painted() {
            self.show(|_| {}, cx);
        }
        verve_electron::trace::mark(verve_electron::trace::Point::WindowShown);
    }

    fn set_background(&self, [r, g, b, a]: [u8; 4], cx: &mut AsyncApp) {
        let color = color_of([r, g, b, a]);
        // An error is a window that is gone, and there is nothing left to paint.
        let _ = self.handle.update(cx, |view, _, cx| {
            view.set_background(Some(color));
            cx.notify();
        });
    }

    /// Hands the window what its page published and the regions it drags by.
    pub fn show(&self, update: impl FnOnce(&mut DomView) + 'static, cx: &mut AsyncApp) {
        // An error is a window that is gone, and there is nothing left to hand it.
        let _ = self.handle.update(cx, |view, _, cx| {
            update(view);
            cx.notify();
        });
    }

    /// Shows a prompt over the window; the answer is the index of the button pressed, `None` when
    /// the prompt went away unanswered. `None` at once for a window that is gone.
    pub fn prompt(
        &self,
        level: PromptLevel,
        message: &str,
        detail: Option<&str>,
        answers: &[PromptButton],
        cx: &mut AsyncApp,
    ) -> Option<impl Future<Output = Option<usize>> + use<>> {
        let asked = self.handle.update(cx, |_, window, cx| {
            window.prompt(level, message, detail, answers, cx)
        });
        asked.ok().map(|chosen| async move { chosen.await.ok() })
    }

    /// The page wants an animation frame (`requestAnimationFrame`, a CSS animation): at GPUI's
    /// next frame of this window the page is sent `Frame`. One is asked at a time, and none for
    /// a window GPUI does not draw.
    ///
    /// Only `on_next_frame`: it runs at the platform's next frame request whether or not the
    /// window is dirty, and wakes the platform's frame source. `request_animation_frame` reads
    /// the rendering view (`current_view`), which does not exist here, outside any render, and
    /// panics.
    ///
    /// A window GPUI does not draw (hidden, minimized: Windows sends it no `WM_PAINT`) never runs
    /// that callback, yet a page that says it wants frames is visible to Electron, which runs
    /// them: a `show: false` window with `paintWhenInitiallyHidden`, or `backgroundThrottling:
    /// false`. So a timer of one frame period backs the callback up and sends the `Frame` itself
    /// while the window is not drawn; the first of the two to come takes the token and the other
    /// does nothing. A drawn window's timer only looks again, one period later.
    ///
    /// Electron 39.8.10's rates for such a page: `throttled` (`backgroundThrottling` on, so the
    /// window is one never shown, as a hidden one has a hidden page that asks for nothing) runs
    /// 60 Hz for its first `FIRST_PAINT` and once a second after; a page that does not throttle
    /// runs at 60 Hz. A window that is drawn takes over at once through `on_next_frame`.
    pub fn ask_frame(&self, throttled: bool, cx: &mut AsyncApp) {
        let Some((token, queue)) = self.frames.request() else {
            return;
        };
        let (frames, native) = (Rc::clone(&self.frames), Rc::clone(&self.native));
        let reporter = Rc::clone(&self.reporter);
        let send = move || {
            reporter.input(ToRendererInput::Frame { now: 0. });
        };
        let since = self.undrawn_since.get().unwrap_or_else(|| {
            let now = Instant::now();
            self.undrawn_since.set(Some(now));
            now
        });
        if queue {
            let on_frame = send.clone();
            let asked = Rc::clone(&frames);
            let done = self.handle.update(cx, move |_, window, _| {
                window.on_next_frame(move |_, _| {
                    if asked.presented() {
                        on_frame();
                    }
                });
            });
            if done.is_err() {
                frames.presented();
                return;
            }
        }
        let due = Rc::clone(&self.frame_due);
        let mut deadline = due.get().max(Instant::now());
        cx.spawn(async move |cx| {
            while frames.pending.get() == Some(token) {
                let look = native.observe();
                let undrawn = !look.visible || look.minimized;
                let slow = throttled && since.elapsed() > FIRST_PAINT;
                let wait = if undrawn && slow {
                    Duration::from_secs(1)
                } else {
                    deadline.saturating_duration_since(Instant::now())
                };
                crate::frame_timer::sleep(wait, cx).await;
                if frames.pending.get() != Some(token) {
                    return;
                }
                let look = native.observe();
                if (!look.visible || look.minimized) && frames.timed(token) {
                    // The next is a period after this one was due, or after now when this one
                    // is late: missed periods are skipped, not caught up in a burst.
                    let (now, next) = (Instant::now(), deadline + FRAME_PERIOD);
                    due.set(if next > now { next } else { now + FRAME_PERIOD });
                    send();
                    return;
                }
                deadline = Instant::now() + FRAME_PERIOD;
            }
        })
        .detach();
    }

    /// Hands the window the display list its page published, and the regions it is dragged by if
    /// the list is a new one. The same list again only ends the wheel's prediction.
    pub fn show_list(&self, list: Arc<DisplayList>, cx: &mut AsyncApp) {
        verve_electron::trace::mark(verve_electron::trace::Point::ListStart);
        let shown = self.handle.update(cx, |view, _, cx| {
            let shown = view.show(Arc::clone(&list));
            if shown != Shown::Unchanged {
                cx.notify();
            }
            shown
        });
        if !matches!(shown, Ok(Shown::New)) {
            return;
        }
        verve_electron::trace::mark(verve_electron::trace::Point::FirstList);
        let regions = regions_of(&list);
        if *self.listed.borrow() != regions {
            self.listed.replace(regions.clone());
            self.set_app_regions(regions, cx);
        }
    }

    /// Hands the window the page its renderer published and where its caret is: what a link, a
    /// field and a cursor are read from, and where the input method puts its candidate window.
    pub fn show_page(
        &self,
        snapshot: verve_dom::Snapshot,
        (caret, applied, gliding): (Option<verve_dom::Rect>, u64, &[verve_dom::NodeId]),
        cx: &mut AsyncApp,
    ) {
        let _ = self.handle.update(cx, |view, window, cx| {
            if view.set_page(snapshot, (caret, applied, gliding)) {
                window.invalidate_character_coordinates();
                cx.notify();
            }
        });
    }

    /// Lightweight acknowledgement when a page processed input or a frame without a new DOM
    /// snapshot (e.g. scroll glide or no-op animation frame).
    pub fn ack_frame(&self, applied: u64, gliding: &[verve_dom::NodeId], cx: &mut AsyncApp) {
        let _ = self.handle.update(cx, |view, _, cx| {
            if view.ack_frame(applied, gliding) {
                cx.notify();
            }
        });
    }

    /// The page now shows the document `generation`; a pop-up of an earlier one is closed.
    pub fn note_document(&self, generation: u64, cx: &mut AsyncApp) {
        let _ = self.handle.update(cx, |view, _, cx| {
            if view.note_document(generation) {
                cx.notify();
            }
        });
    }

    /// Opens the pop-up of the drop-down `<select>` the page asked for, from the list it was
    /// handed. The window is drawn again.
    pub fn open_popup(&self, select: verve_dom::NodeId, cx: &mut AsyncApp) {
        let _ = self.handle.update(cx, |view, _, cx| {
            if view.open_popup(select) {
                cx.notify();
            }
        });
    }

    /// Hands the window the pictures its page has decoded.
    pub fn show_images(&self, table: Arc<ImageTable>, cx: &mut AsyncApp) {
        let _ = self.handle.update(cx, |view, _, cx| {
            if view.show_images(table) {
                cx.notify();
            }
        });
    }

    /// Hands the window the latest live video frame table without rebuilding its display list.
    pub fn show_videos(&self, table: Arc<VideoFrameTable>, cx: &mut AsyncApp) {
        let _ = self.handle.update(cx, |view, _, cx| {
            if view.show_videos(table) {
                cx.notify();
            }
        });
    }

    /// What the window draws now: its display list, how big the page was drawn, the color under
    /// it and the pictures the list names. `None` for a window that is gone.
    pub fn look(&self, cx: &mut AsyncApp) -> Option<Look> {
        self.handle
            .update(cx, |view, _, _| {
                Some((
                    view.list()?,
                    view.viewport(),
                    view.background(),
                    view.images(),
                ))
            })
            .ok()
            .flatten()
    }

    /// Sets the regions the window is dragged by.
    pub fn set_app_regions(&self, regions: Vec<AppRegion>, cx: &mut AsyncApp) {
        self.reporter.drag.replace(regions.clone());
        self.show(move |view| view.set_app_regions(regions), cx);
    }

    /// The window was asked to close and the main process has not said no: ask it.
    pub fn ask_to_close(&self) {
        self.asked.set(Some(Instant::now()));
        self.reporter.say(WindowEvent::CloseRequested);
    }

    /// The main process answered a close.
    pub fn answered(&self) {
        self.asked.set(None);
    }

    /// The window goes without asking, and the main process is told once.
    pub fn destroy(self, cx: &mut AsyncApp) {
        self.frames.pending.set(None);
        self.native.release();
        // An error is a window GPUI already dropped: it is gone, as was asked.
        let _ = self
            .handle
            .update(cx, |_, window, _| window.remove_window());
        self.reporter.close();
    }
}

/// A person asks to close window `id`. A close is asked once: more clicks wait for the answer,
/// and only one that has waited too long gives up on it.
fn user_closes(asked: &Cell<Option<Instant>>, reporter: &Reporter, inbox: &Inbox, id: WindowId) {
    match asked.get() {
        Some(since) if since.elapsed() >= UNRESPONSIVE => {
            verve_electron::log::stderr_line(format_args!(
                "electron: window {id} did not answer a close for {UNRESPONSIVE:?}; closing it"
            ));
            inbox.push(ToShell::Window {
                window: id,
                op: WindowOp::Destroy,
            });
        }
        Some(_) => {}
        None => {
            asked.set(Some(Instant::now()));
            reporter.say(WindowEvent::CloseRequested);
        }
    }
}

/// `bounds` with the sides that were given replaced.
fn merged(
    bounds: Rect,
    x: Option<f32>,
    y: Option<f32>,
    width: Option<f32>,
    height: Option<f32>,
) -> Rect {
    Rect {
        x: x.unwrap_or(bounds.x),
        y: y.unwrap_or(bounds.y),
        width: width.unwrap_or(bounds.width),
        height: height.unwrap_or(bounds.height),
    }
}

/// `bounds` moved to the middle of `area`.
fn centred(bounds: Rect, area: Rect) -> Rect {
    Rect {
        x: area.x + (area.width - bounds.width) / 2.,
        y: area.y + (area.height - bounds.height) / 2.,
        ..bounds
    }
}

/// The display a new window opens on: the primary one.
pub(crate) fn primary(cx: &AsyncApp) -> Option<Display> {
    let displays = platform::displays(cx);
    let index = displays
        .iter()
        .position(|display| display.primary)
        .unwrap_or(0);
    displays.into_iter().nth(index)
}

#[cfg(test)]
mod tests {
    use super::FrameRequests;

    #[test]
    fn hidden_ticks_share_one_callback_until_the_window_returns() {
        let frames = FrameRequests::default();
        for i in 0..600 {
            let (token, queue) = frames.request().unwrap();
            assert_eq!(queue, i == 0);
            assert_eq!(frames.request(), None);
            assert!(frames.timed(token));
        }
        let (current, queue) = frames.request().unwrap();
        assert!(!queue);
        assert!(!frames.timed(current - 1));
        assert!(frames.presented());
        assert!(!frames.timed(current));
        assert!(frames.request().unwrap().1);
    }

    #[test]
    fn a_late_frame_after_a_hidden_tick_does_not_send_twice() {
        let frames = FrameRequests::default();
        let (first, _) = frames.request().unwrap();
        assert!(frames.timed(first));
        assert!(!frames.presented());
        let (next, queue) = frames.request().unwrap();
        assert!(queue);
        assert!(!frames.timed(first));
        assert!(frames.timed(next));
    }
}

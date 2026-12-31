//! A shell for a machine with no display: it does with the messages it is sent what the GPUI
//! shell does, keeps the window state they add up to, and can be told that a person did
//! something. P00 builds its end-to-end assertions on this, and the state machine here — the
//! rules are in [`window`] — is the one the real shell runs: P34 keeps them in step.
//!
//! Pages lay themselves out on their own threads (`verve-layout`, with its headless text
//! measurer), so `getBoundingClientRect` and the observers answer without a drawer. The shell
//! never waits for a page or the main process: it is called on their threads.

mod menu;
mod window;

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use verve_dom::{ClipboardData, Snapshot};

/// The headless display's frame interval, in milliseconds: 60 Hz.
const FRAME_MS: u64 = 16;

pub use menu::{HeadlessPopup, HeadlessTray};
pub use window::HeadlessWindow;

use crate::accelerator::Accelerator;
use crate::hub::{CaptureRect, Hub, ShellPort};
use crate::ids::{ContentsId, WindowId};
use crate::msg::{
    AppEvent, AppOp, DialogReply, DialogResult, DialogSpec, Display, DragInput, FromShell,
    InspectorEvent, MenuId, MenuSpec, Rect, ToRendererInput, ToShell, TrayEvent, TrayId,
    WindowEvent, WindowOp, WindowOptions,
};
use crate::pixels::{NativeImage, Representation};
use window::Window;

type CaptureHook =
    Arc<dyn Fn(ContentsId, Option<CaptureRect>) -> Option<NativeImage> + Send + Sync>;

/// What a headless shell is told about the machine it pretends to be.
#[derive(Clone, Debug)]
pub struct HeadlessOptions {
    /// The displays; the first is the primary one that windows open on.
    pub displays: Vec<Display>,
    /// Whether the system theme is dark: what each page's `prefers-color-scheme` is told.
    pub dark: bool,
    /// Whether each message to the shell is also written to standard error as a line, like
    /// `[window 1] create 800x600 "title"`, for a person watching an app run.
    pub trace: bool,
}

impl Default for HeadlessOptions {
    /// One 1920 x 1080 display at 1x, a light theme.
    fn default() -> Self {
        Self {
            displays: vec![Display::default()],
            dark: false,
            trace: false,
        }
    }
}

/// The shell of a machine with no display.
pub struct HeadlessShell {
    /// Held weakly: the Hub holds the shell, and neither keeps the other alive.
    hub: Weak<Hub>,
    /// This shell, for the thread that wakes it when a page's next frame is due.
    me: Weak<HeadlessShell>,
    displays: Mutex<Vec<Display>>,
    trace: bool,
    state: Mutex<State>,
    desk: Mutex<DialogDesk>,
    capture_hook: Mutex<Option<CaptureHook>>,
}

/// The dialogs a headless shell was asked for and how they are answered: from the answers a test
/// queued, else at once with what a person who changes nothing and presses Enter answers (a
/// cancel, the default button), else not at all while the test holds them.
#[derive(Default)]
struct DialogDesk {
    presets: VecDeque<DialogResult>,
    hold: bool,
    asked: Vec<(u64, DialogSpec)>,
    waiting: BTreeMap<u64, DialogReply>,
}

#[derive(Default)]
struct State {
    /// 命令行没有历史查询者。嵌入式 shell 即使开启 trace 也要保留既有查询语义。
    live_only: bool,
    received: Vec<ToShell>,
    windows: BTreeMap<WindowId, Window>,
    pages: BTreeMap<ContentsId, Page>,
    menus: menu::Desk,
    dark: bool,
    exit: Option<i32>,
    /// The pages whose inspector window is open, in the order they were opened.
    inspectors: Vec<ContentsId>,
    /// What the clipboard of this machine holds: the headless shell keeps its own, in memory, so
    /// that no test reaches the user's.
    clipboard: ClipboardData,
}

/// What the shell has of a page: the last document it published.
#[derive(Default)]
struct Page {
    snapshot: Option<Snapshot>,
    /// The display list and the decoded pictures it names, as last published.
    list: Option<Arc<verve_layout::DisplayList>>,
    images: Option<Arc<verve_layout::ImageTable>>,
    /// The page asked for animation frames in its last view, and when it was sent one.
    wants_frame: bool,
    last_frame: Option<std::time::Instant>,
    /// A thread sleeps until the next frame is due, to look again.
    frame_waiting: bool,
}

/// What a message did, to be said to the app once the shell's own state is let go.
#[derive(Default)]
struct Outcome {
    events: Vec<FromShell>,
    inputs: Vec<(ContentsId, ToRendererInput)>,
}

impl Outcome {
    /// `events` of `window`, and what each tells its page.
    fn window(&mut self, window: &Window, events: Vec<WindowEvent>, scale: f32) {
        let shown = &window.shown;
        for event in events {
            let input = match &event {
                #[cfg(feature = "browser-components")]
                WindowEvent::BrowserComponentsApplied
                | WindowEvent::BrowserComponentsChanged(_) => {
                    let (width, height) =
                        window.viewport_of(shown.bounds.width, shown.bounds.height);
                    Some(ToRendererInput::Viewport {
                        width,
                        height,
                        scale,
                    })
                }
                WindowEvent::Resized { width, height } => {
                    let (width, height) = window.viewport_of(*width, *height);
                    Some(ToRendererInput::Viewport {
                        width,
                        height,
                        scale,
                    })
                }
                // A page is drawn while its window is shown and not minimized.
                WindowEvent::Shown
                | WindowEvent::Hidden
                | WindowEvent::Minimized
                | WindowEvent::Restored => Some(ToRendererInput::Visibility(
                    shown.visible && !shown.minimized,
                )),
                WindowEvent::Focus => Some(ToRendererInput::Focus(true)),
                WindowEvent::Blur => Some(ToRendererInput::Focus(false)),
                _ => None,
            };
            self.inputs
                .extend(input.map(|input| (shown.contents, input)));
            self.events.push(FromShell::Window {
                window: shown.id,
                event,
            });
        }
    }
}

/// The pages whose frame is due now, and those whose frame is due after the wait given.
type DueFrames = (Vec<ContentsId>, Vec<(ContentsId, Duration)>);

impl State {
    /// Takes the view of each page in `open`; the windows whose page painted for the first time.
    fn take_views(&mut self, hub: &Hub, open: &[ContentsId]) -> Vec<WindowId> {
        let mut painted = Vec::new();
        for &contents in open {
            let Some(view) = hub.renderer_view(contents) else {
                continue;
            };
            let page = self.pages.entry(contents).or_default();
            // 只有嵌入 API 的 display_list() 使用这两个引用。首绘和帧调度独立于它们。
            if !self.live_only {
                page.list = view.display_list.or(page.list.take());
                page.images = Some(view.images);
            }
            page.wants_frame = view.wants_frame;
            let Some(update) = view.update else {
                continue;
            };
            self.settle(contents, update.snapshot);
            // The first snapshot of a window that is shown is its first paint.
            let shown = self.windows.values_mut().find(|window| {
                window.shown.contents == contents && window.shown.visible && !window.painted
            });
            if let Some(window) = shown {
                window.painted = true;
                painted.push(window.shown.id);
            }
        }
        painted
    }

    /// The display's frames: one every 16 ms to each page of `open` that wants them. The page says
    /// when it is out of sight (`wants_frame` is false then), as a window of `show: false` has a
    /// visible page and runs frames, so the window's own visibility is no test here.
    fn due_frames(&mut self, open: &[ContentsId]) -> DueFrames {
        let now = std::time::Instant::now();
        let interval = Duration::from_millis(FRAME_MS);
        let mut frames = Vec::new();
        let mut later = Vec::new();
        for &contents in open {
            let page = self.pages.entry(contents).or_default();
            if !page.wants_frame {
                continue;
            }
            let since = page.last_frame.map(|last| now.duration_since(last));
            if since.is_none_or(|since| since >= interval) {
                page.last_frame = Some(now);
                frames.push(contents);
            } else if let (Some(since), false) = (since, page.frame_waiting) {
                // Nothing wakes the shell when a page's turn publishes the same view again, so a
                // thread does, when the frame is due.
                page.frame_waiting = true;
                later.push((contents, interval - since));
            }
        }
        (frames, later)
    }

    /// What the shell does with a message, and what it says back.
    fn apply(&mut self, msg: ToShell, primary: &Display) -> Outcome {
        let mut out = Outcome::default();
        match &msg {
            ToShell::CreateWindow {
                window,
                contents,
                options,
            } => self.create_window((*window, *contents), options, primary, &mut out),
            ToShell::Window { window, op } => self.apply_op(*window, op, primary, &mut out),
            ToShell::Menu(op) => self.menus.apply(op, &mut out),
            ToShell::ErrorBox { .. }
            | ToShell::Dialog { .. }
            | ToShell::SetThemeSource(_)
            | ToShell::App(_)
            | ToShell::InspectorReply { .. } => {}
            ToShell::WriteClipboard { text, html, custom } => {
                let image = custom.iter().find(|(kind, _)| kind == "image/png");
                self.clipboard = ClipboardData {
                    text: text.clone(),
                    html: html.clone(),
                    files: Vec::new(),
                    image_png: image.map(|(_, bytes)| bytes.clone()),
                };
            }
            ToShell::ReadClipboard { contents, call } => {
                let data = self.clipboard.clone();
                let input = ToRendererInput::ClipboardContents { call: *call, data };
                out.inputs.push((*contents, input));
            }
            ToShell::Inspector { contents, open } => {
                self.inspectors.retain(|page| page != contents);
                if *open {
                    self.inspectors.push(*contents);
                }
            }
            ToShell::Quit { exit_code } => {
                self.exit = Some(*exit_code);
                if self.live_only {
                    self.windows.clear();
                    self.pages.clear();
                    self.inspectors.clear();
                } else {
                    self.windows.values_mut().for_each(|window| {
                        window.close();
                    });
                }
            }
        }
        if !self.live_only {
            self.received.push(msg);
        }
        out
    }

    /// 同一个页面可能暂时由多个窗口引用。先更新窗口表，再判断最后一个引用是否消失。
    fn release_unused_page(&mut self, contents: ContentsId) {
        if !self
            .windows
            .values()
            .any(|window| window.shown.contents == contents)
        {
            self.pages.remove(&contents);
            self.inspectors.retain(|page| *page != contents);
        }
    }

    /// A window of `options`, and the viewport, scheme and focus its page is told.
    fn create_window(
        &mut self,
        (window, contents): (WindowId, ContentsId),
        options: &WindowOptions,
        primary: &Display,
        out: &mut Outcome,
    ) {
        let created = Window::new(window, contents, options, primary);
        let bounds = created.shown.bounds;
        let (width, height) = created.viewport_of(bounds.width, bounds.height);
        out.inputs.push((
            contents,
            ToRendererInput::Viewport {
                width,
                height,
                scale: primary.scale_factor,
            },
        ));
        out.inputs
            .push((contents, ToRendererInput::ColorScheme { dark: self.dark }));
        if created.shown.focused {
            out.inputs.push((contents, ToRendererInput::Focus(true)));
        }
        let previous = self.windows.insert(window, created);
        if self.live_only
            && let Some(previous) = previous
            && previous.shown.contents != contents
        {
            self.release_unused_page(previous.shown.contents);
        }
    }

    fn apply_op(&mut self, id: WindowId, op: &WindowOp, primary: &Display, out: &mut Outcome) {
        let Some(window) = self.windows.get_mut(&id) else {
            return;
        };
        let events = match op {
            // Closing is the page's to cancel, so it is asked first.
            WindowOp::Close => {
                out.events.push(FromShell::Window {
                    window: id,
                    event: WindowEvent::CloseRequested,
                });
                return;
            }
            WindowOp::Destroy | WindowOp::CloseAnswer { prevented: false } => {
                // The page's inspector goes with its window.
                if !self.live_only {
                    self.inspectors
                        .retain(|page| *page != window.shown.contents);
                }
                window.close()
            }
            _ => window.apply(op, primary),
        };
        out.window(window, events, primary.scale_factor);
        if self.live_only && window.shown.closed {
            let contents = window.shown.contents;
            self.windows.remove(&id);
            self.release_unused_page(contents);
            return;
        }
        // A window shown with its page already drawn gets its first paint now.
        let drawn = |pages: &BTreeMap<ContentsId, Page>| {
            pages
                .get(&window.shown.contents)
                .is_some_and(|page| page.snapshot.is_some())
        };
        if window.shown.visible && !window.painted && drawn(&self.pages) {
            window.painted = true;
            out.events.push(FromShell::Window {
                window: id,
                event: WindowEvent::FirstPaint,
            });
        }
    }

    /// Takes a view the page published.
    fn settle(&mut self, contents: ContentsId, snapshot: Snapshot) {
        self.pages.entry(contents).or_default().snapshot = Some(snapshot);
    }
}

impl HeadlessShell {
    /// A shell that takes this app's messages: from now on the Hub sends them here, and keeps
    /// every console line the app writes.
    pub fn new(hub: &Arc<Hub>, options: HeadlessOptions) -> Arc<Self> {
        Self::attach(hub, options, false)
    }

    fn attach(hub: &Arc<Hub>, options: HeadlessOptions, live_only: bool) -> Arc<Self> {
        let shell = Arc::new_cyclic(|me| Self {
            hub: Arc::downgrade(hub),
            me: me.clone(),
            displays: Mutex::new(options.displays.clone()),
            trace: options.trace,
            state: Mutex::new(State {
                live_only,
                dark: options.dark,
                ..State::default()
            }),
            desk: Mutex::new(DialogDesk::default()),
            capture_hook: Mutex::new(None),
        });
        // `screen` is right from the first line: the main process is not up to hear it said.
        hub.set_displays(options.displays.clone());
        hub.record_console();
        hub.record_page_events();
        hub.set_shell(shell.clone());
        shell
    }

    /// Every window this app made, open or closed.
    pub fn windows(&self) -> Vec<HeadlessWindow> {
        self.state()
            .windows
            .values()
            .map(|window| window.shown.clone())
            .collect()
    }

    /// Everything the main process asked of the shell, in order.
    pub fn received(&self) -> Vec<ToShell> {
        self.state().received.clone()
    }

    /// The code the app ended with, once it has.
    pub fn exit_code(&self) -> Option<i32> {
        self.state().exit
    }

    /// Installs a custom capture handler for `webContents.capturePage` tests.
    pub fn set_capture_hook(
        &self,
        hook: Option<
            impl Fn(ContentsId, Option<CaptureRect>) -> Option<NativeImage> + Send + Sync + 'static,
        >,
    ) {
        *self.capture_hook.lock().unwrap_or_else(|p| p.into_inner()) =
            hook.map(|h| Arc::new(h) as CaptureHook);
    }

    /// The document `window`'s page last published, as a drawer would have it.
    pub fn snapshot(&self, window: WindowId) -> Option<Snapshot> {
        self.pump();
        let state = self.state();
        let contents = state.windows.get(&window)?.shown.contents;
        state.pages.get(&contents)?.snapshot.clone()
    }

    /// The display list `window`'s page last published, with the pictures it names.
    pub fn display_list(
        &self,
        window: WindowId,
    ) -> Option<(
        Arc<verve_layout::DisplayList>,
        Arc<verve_layout::ImageTable>,
    )> {
        self.pump();
        let state = self.state();
        let contents = state.windows.get(&window)?.shown.contents;
        let page = state.pages.get(&contents)?;
        Some((page.list.clone()?, page.images.clone()?))
    }

    /// A person clicked `window`'s close button: the main process is asked, a `'close'`
    /// listener may keep the window, and the answer closes it.
    pub fn user_close(&self, window: WindowId) {
        self.say(FromShell::Window {
            window,
            event: WindowEvent::CloseRequested,
        });
    }

    /// A person dragged `window`'s edge to `width` x `height`; a window that cannot be resized
    /// stays as it is.
    pub fn resize(&self, window: WindowId, width: f32, height: f32) {
        let scale = self.primary().scale_factor;
        let mut out = Outcome::default();
        if let Some(found) = self.state().windows.get_mut(&window) {
            let events = found.resize(width, height);
            out.window(found, events, scale);
        }
        self.deliver(out);
    }

    /// 模拟用户提交布局，先改变实际网页视口，再通知该窗口的主进程监听器。
    #[cfg(feature = "browser-components")]
    pub fn commit_browser_components(
        &self,
        window: WindowId,
        mut config: verve_browser_components::Config,
    ) {
        let scale = self.primary().scale_factor;
        let mut out = Outcome::default();
        if let Some(found) = self.state().windows.get_mut(&window)
            && !found.shown.closed
            && found.browser_components.is_some()
        {
            config.normalize();
            found.browser_components = Some(config.clone());
            out.window(
                found,
                vec![WindowEvent::BrowserComponentsChanged(config)],
                scale,
            );
        }
        self.deliver(out);
    }

    /// A person clicked the first element of `window`'s page that `selector` matches.
    pub fn click(&self, window: WindowId, selector: &str) {
        let selector = selector.to_owned();
        self.on_page(window, move |page| {
            if !page.click(&selector) {
                crate::log::stderr!("headless: no element matches {selector}");
            }
        });
    }

    /// A person typed `text` into whatever has the focus in `window`.
    pub fn type_text(&self, window: WindowId, text: &str) {
        let text = text.to_owned();
        self.on_page(window, move |page| page.type_text(&text));
    }

    /// An input method did `event` to the field or editable region of `window`'s page that has
    /// the keyboard.
    pub fn compose(&self, window: WindowId, event: crate::msg::CompositionEvent) {
        self.on_page(window, move |page| {
            page.input(crate::msg::ToRendererInput::Composition(event))
        });
    }

    /// What this shell's clipboard holds: what a page last copied, or [`HeadlessShell::set_clipboard`].
    pub fn clipboard(&self) -> ClipboardData {
        self.state().clipboard.clone()
    }

    /// Puts `data` on this shell's clipboard, as another program would.
    pub fn set_clipboard(&self, data: ClipboardData) {
        self.state().clipboard = data;
    }

    /// Something is dragged in from the system and is now at `pointer` over `window`'s page.
    pub fn drag_enter(&self, window: WindowId, data: verve_dom::ExternalDrag, x: f32, y: f32) {
        let pointer = verve_dom::Pointer {
            x,
            y,
            ..Default::default()
        };
        self.drag(window, DragInput::Enter { data, pointer });
    }

    /// The drag moved to (`x`, `y`).
    pub fn drag_over(&self, window: WindowId, x: f32, y: f32) {
        let pointer = verve_dom::Pointer {
            x,
            y,
            ..Default::default()
        };
        self.drag(window, DragInput::Over { pointer });
    }

    /// The drag left the window.
    pub fn drag_leave(&self, window: WindowId) {
        self.drag(window, DragInput::Leave);
    }

    /// The drag was let go at (`x`, `y`).
    pub fn drop_at(&self, window: WindowId, x: f32, y: f32) {
        let pointer = verve_dom::Pointer {
            x,
            y,
            ..Default::default()
        };
        self.drag(window, DragInput::Drop { pointer });
    }

    fn drag(&self, window: WindowId, drag: DragInput) {
        self.on_page(window, move |page| {
            page.input(crate::msg::ToRendererInput::Drag(drag))
        });
    }

    /// A person chose menu item `item`.
    pub fn menu_click(&self, item: u32) {
        self.say(FromShell::MenuClicked {
            menu_item: item,
            window: None,
            triggered_by_accelerator: false,
            modifiers: verve_dom::Modifiers::default(),
        });
    }

    /// The application menu, as the main process last sent it.
    pub fn application_menu(&self) -> Option<MenuSpec> {
        self.state().menus.application_menu()
    }

    /// The menu `window` shows: its own, else (on macOS) the application menu.
    pub fn menu_of(&self, window: WindowId) -> Option<MenuSpec> {
        self.state().menus.book.menu_of(window).cloned()
    }

    /// The menu the main process last sent as `id`.
    pub fn menu(&self, id: MenuId) -> Option<MenuSpec> {
        self.state().menus.book.menu(id).cloned()
    }

    /// Every popup the main process asked for, in order. Each opened and closed at once, with
    /// nothing chosen.
    pub fn popups(&self) -> Vec<HeadlessPopup> {
        self.state().menus.popups.clone()
    }

    /// The tray icons the app made, by number.
    pub fn trays(&self) -> BTreeMap<TrayId, HeadlessTray> {
        self.state().menus.trays.clone()
    }

    /// A person did `event` to tray icon `tray`.
    pub fn tray_event(&self, tray: TrayId, event: TrayEvent) {
        self.say(FromShell::Tray {
            tray,
            event,
            bounds: Rect {
                x: 1800.,
                y: 1040.,
                width: 16.,
                height: 16.,
            },
            position: Some((1808., 1048.)),
            modifiers: verve_dom::Modifiers::default(),
        });
    }

    /// The pages whose inspector window is open, in the order they were opened: the headless
    /// shell draws none, so this is what the main process asked for.
    pub fn open_inspectors(&self) -> Vec<ContentsId> {
        self.state().inspectors.clone()
    }

    /// The answers the inspector windows were given to their REPL, as
    /// `(page, call, text, is_error)`, in order.
    pub fn inspector_replies(&self) -> Vec<(ContentsId, u64, String, bool)> {
        let received = self.state().received.clone();
        received
            .into_iter()
            .filter_map(|msg| match msg {
                ToShell::InspectorReply {
                    contents,
                    call,
                    text,
                    is_error,
                } => Some((contents, call, text, is_error)),
                _ => None,
            })
            .collect()
    }

    /// A person closes the inspector window of page `contents`, if it is open.
    pub fn close_inspector(&self, contents: ContentsId) {
        let was_open = {
            let mut state = self.state();
            let open = state.inspectors.contains(&contents);
            state.inspectors.retain(|page| *page != contents);
            open
        };
        if was_open {
            self.say(FromShell::Inspector {
                contents,
                event: InspectorEvent::Closed,
            });
        }
    }

    /// The inspector window of page `contents` gains (`true`) or loses the focus.
    pub fn focus_inspector(&self, contents: ContentsId, focused: bool) {
        let event = if focused {
            InspectorEvent::Focused
        } else {
            InspectorEvent::Blurred
        };
        self.say(FromShell::Inspector { contents, event });
    }

    /// The global shortcuts the app registered, by the number it was registered under.
    pub fn shortcuts(&self) -> BTreeMap<u32, Accelerator> {
        self.state().menus.shortcuts.clone()
    }

    /// Whether the system takes the global shortcuts the app registers from now on. It does,
    /// until a test says it does not.
    pub fn accept_shortcuts(&self, accept: bool) {
        self.state().menus.refuse_shortcuts = !accept;
    }

    /// The system hands the app global shortcut `id`.
    pub fn press_shortcut(&self, id: u32) {
        self.say(FromShell::Shortcut { id });
    }

    /// A person pressed `key` in `window` and let go. A key `before-input-event` listeners are
    /// asked of goes to the main process first; the page hears it, and the main process looks the
    /// menu's accelerators up only if the page left the key down alone (as the GPUI shell does).
    pub fn press_key(&self, window: WindowId, key: verve_dom::Key) {
        self.key_event(window, true, key.clone());
        self.key_event(window, false, key);
    }

    /// A person held `key` in `window`: it went down, auto-repeated `repeats` more times
    /// (`repeat: true` each) and came up once.
    pub fn hold_key(&self, window: WindowId, key: verve_dom::Key, repeats: usize) {
        self.key_event(window, true, key.clone());
        for _ in 0..repeats {
            let again = verve_dom::Key {
                repeat: true,
                ..key.clone()
            };
            self.key_event(window, true, again);
        }
        self.key_event(window, false, key);
    }

    fn key_event(&self, window: WindowId, down: bool, key: verve_dom::Key) {
        let Some(contents) = self.state().windows.get(&window).map(|w| w.shown.contents) else {
            return;
        };
        let intercepted = self
            .hub
            .upgrade()
            .is_some_and(|hub| hub.intercepts_keys(contents));
        if intercepted {
            self.say(FromShell::KeyForContents {
                contents,
                down,
                key,
            });
            return;
        }
        self.input(contents, ToRendererInput::Key { down, key });
    }

    /// The system theme changed.
    pub fn set_dark(&self, dark: bool) {
        let contents: Vec<_> = {
            let mut state = self.state();
            state.dark = dark;
            state.pages.keys().copied().collect()
        };
        for contents in contents {
            self.input(contents, ToRendererInput::ColorScheme { dark });
        }
        self.say(FromShell::App(AppEvent::ThemeChanged { dark }));
    }

    /// The displays change: the main process hears `display-added`, `display-removed` and
    /// `display-metrics-changed` for what differs.
    pub fn set_displays(&self, displays: Vec<Display>) {
        *self.displays.lock().unwrap_or_else(|p| p.into_inner()) = displays.clone();
        self.say(FromShell::Displays(displays));
    }

    /// Answers the next dialog with `result`, before any held or default answer.
    pub fn queue_dialog_answer(&self, result: DialogResult) {
        self.desk().presets.push_back(result);
    }

    /// Holds dialogs until [`HeadlessShell::answer_dialog`] answers them, as a person takes their
    /// time; `false` goes back to answering at once.
    pub fn hold_dialogs(&self, hold: bool) {
        self.desk().hold = hold;
    }

    /// Every dialog asked for so far, `(call, spec)`, in order.
    pub fn dialogs(&self) -> Vec<(u64, DialogSpec)> {
        self.desk().asked.clone()
    }

    /// Answers the held dialog `call`; `false` if none is waiting under that number.
    pub fn answer_dialog(&self, call: u64, result: DialogResult) -> bool {
        let waiting = self.desk().waiting.remove(&call);
        waiting.is_some_and(|reply| self.reply(call, reply, result))
    }

    fn desk(&self) -> MutexGuard<'_, DialogDesk> {
        self.desk.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A dialog: answered from a preset, at once, or when the test says.
    fn dialog(&self, call: u64, spec: &DialogSpec, reply: &DialogReply) {
        let result = {
            let mut desk = self.desk();
            desk.asked.push((call, spec.clone()));
            let preset = desk.presets.pop_front();
            match preset {
                Some(result) => Some(result),
                None if desk.hold => {
                    desk.waiting.insert(call, reply.clone());
                    None
                }
                None => Some(spec.default_answer()),
            }
        };
        if let Some(result) = result {
            self.reply(call, reply.clone(), result);
        }
    }

    /// Says a dialog's answer where the dialog asked for it. `false` when the main process
    /// stopped waiting on it.
    fn reply(&self, call: u64, reply: DialogReply, result: DialogResult) -> bool {
        match reply {
            DialogReply::Sync(answer) => answer.send(result).is_ok(),
            DialogReply::Async => {
                self.say(FromShell::DialogResult { call, result });
                true
            }
        }
    }

    fn primary(&self) -> Display {
        let displays = self.displays.lock().unwrap_or_else(|p| p.into_inner());
        (displays.iter().find(|display| display.primary))
            .or(displays.first())
            .cloned()
            .expect("a headless shell has a display")
    }

    fn say(&self, msg: FromShell) {
        if let Some(hub) = self.hub.upgrade() {
            hub.from_shell(msg);
        }
    }

    fn input(&self, contents: ContentsId, msg: ToRendererInput) {
        if let Some(hub) = self.hub.upgrade() {
            hub.input(contents, msg);
        }
    }

    fn deliver(&self, out: Outcome) {
        for (contents, input) in out.inputs {
            self.input(contents, input);
        }
        for event in out.events {
            self.say(event);
        }
    }

    /// Runs `job` on the page `window` shows, if it is open.
    fn on_page(
        &self,
        window: WindowId,
        job: impl FnOnce(&mut crate::RendererGuest) + Send + 'static,
    ) {
        let contents = self.state().windows.get(&window).map(|w| w.shown.contents);
        if let (Some(hub), Some(contents)) = (self.hub.upgrade(), contents) {
            hub.on_renderer(contents, job);
        }
    }

    /// Takes the views the pages published: the document each window shows, and its first paint.
    fn pump(&self) {
        let Some(hub) = self.hub.upgrade() else {
            return;
        };
        let mut state = self.state();
        let open: Vec<_> = state
            .windows
            .values()
            .filter(|window| !window.shown.closed)
            .map(|window| window.shown.contents)
            .collect();
        let painted = state.take_views(&hub, &open);
        let (frames, later) = state.due_frames(&open);
        drop(state);
        for contents in frames {
            hub.input(contents, ToRendererInput::Frame { now: 0. });
        }
        for (contents, wait) in later {
            let shell = self.me.clone();
            std::thread::spawn(move || {
                std::thread::sleep(wait);
                if let Some(shell) = shell.upgrade() {
                    if let Some(page) = shell.state().pages.get_mut(&contents) {
                        page.frame_waiting = false;
                    }
                    shell.pump();
                }
            });
        }
        for window in painted {
            self.say(FromShell::Window {
                window,
                event: WindowEvent::FirstPaint,
            });
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Runs the app whose script is `entry` on a headless shell that traces to standard error, and
/// answers the code it ends with: `electron --headless`.
pub fn run(hub: &Arc<Hub>, program: crate::hub::Program) -> i32 {
    let options = HeadlessOptions {
        trace: true,
        ..HeadlessOptions::default()
    };
    let shell = HeadlessShell::attach(hub, options, true);
    hub.start(program);
    loop {
        if let Some(code) = shell.exit_code() {
            return code;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A message to the shell as one line of the trace.
fn describe(msg: &ToShell) -> String {
    match msg {
        ToShell::CreateWindow {
            window, options, ..
        } => format!(
            "[window {window}] create {}x{} {:?}",
            options.width, options.height, options.title
        ),
        // 应用标签和页面状态可能携带本地路径、长 data URL、查询凭据和未激活文档。
        // 无头验证只需要知道哪个窗口收到了几项数据，不展开整份内容。
        #[cfg(feature = "browser-components")]
        ToShell::Window {
            window,
            op: WindowOp::SetBrowserTabs(tabs),
        } => {
            format!(
                "[window {window}] SetBrowserTabs (count={})",
                tabs.tabs.len()
            )
        }
        #[cfg(feature = "browser-components")]
        ToShell::Window {
            window,
            op: WindowOp::SetBrowserPage(page),
        } => {
            format!(
                "[window {window}] SetBrowserPage (loading={})",
                page.loading
            )
        }
        ToShell::Window { window, op } => format!("[window {window}] {op:?}"),
        ToShell::Menu(op) => format!("[menu] {}", menu::describe(op)),
        ToShell::Quit { exit_code } => format!("[app] quit {exit_code}"),
        ToShell::ErrorBox { title, content } => format!("[app] error box {title:?} {content:?}"),
        ToShell::Dialog { call, spec, .. } => format!("[dialog {call}] {spec:?}"),
        ToShell::SetThemeSource(source) => format!("[app] theme source {source:?}"),
        // An icon's pixels are no line of text.
        ToShell::App(AppOp::DockIcon(icon)) => {
            let size = icon.as_ref().map(|icon| icon.size());
            format!("[app] DockIcon {size:?}")
        }
        ToShell::App(op) => format!("[app] {op:?}"),
        ToShell::Inspector { contents, open } => format!("[inspector {contents}] open {open}"),
        ToShell::WriteClipboard { text, html, custom } => format!(
            "[clipboard] write {text:?} {html:?} {} other formats",
            custom.len()
        ),
        ToShell::ReadClipboard { contents, call } => {
            format!("[clipboard] read #{call} for {contents}")
        }
        ToShell::InspectorReply {
            contents,
            call,
            text,
            is_error,
        } => format!("[inspector {contents}] reply #{call} error {is_error}: {text}"),
    }
}

#[cfg(all(test, feature = "browser-components"))]
#[test]
fn component_traces_do_not_expand_page_addresses_and_background_tabs() {
    use crate::msg::{BrowserPage, BrowserTab, BrowserTabs};
    let trace = |op| describe(&ToShell::Window { window: 8, op });
    let url = String::from("file:///private/folder/?token=example");
    let tab = BrowserTab {
        id: "draft".into(),
        url: url.clone(),
        ..Default::default()
    };
    let tabs = BrowserTabs {
        tabs: vec![tab],
        active_id: None,
    };
    let page = BrowserPage {
        url,
        ..Default::default()
    };
    assert_eq!(
        trace(WindowOp::SetBrowserTabs(tabs)),
        "[window 8] SetBrowserTabs (count=1)"
    );
    assert_eq!(
        trace(WindowOp::SetBrowserPage(page)),
        "[window 8] SetBrowserPage (loading=false)"
    );
}

impl ShellPort for HeadlessShell {
    fn supports_browser_components(&self) -> bool {
        cfg!(feature = "browser-components")
    }

    fn send(&self, msg: ToShell) {
        if self.trace {
            crate::log::stderr!("{}", describe(&msg));
        }
        if let ToShell::Dialog {
            call, spec, reply, ..
        } = &msg
        {
            self.dialog(*call, spec, reply);
        }
        // Nothing is said back to the main process while the shell's own state is held: a window
        // that closed is reported once this message is done with.
        let out = {
            let primary = self.primary();
            self.state().apply(msg, &primary)
        };
        self.deliver(out);
    }

    fn wake(&self) {
        self.pump();
    }

    fn capture_page(&self, contents: ContentsId, rect: Option<CaptureRect>) -> Option<NativeImage> {
        self.pump();
        let hook = self
            .capture_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = hook {
            return hook(contents, rect);
        }
        let state = self.state();
        let window = state
            .windows
            .values()
            .find(|w| w.shown.contents == contents && !w.shown.closed)?;
        let (vw, vh) = window.viewport_of(window.shown.bounds.width, window.shown.bounds.height);
        let width = vw.round().max(1.0) as u32;
        let height = vh.round().max(1.0) as u32;
        let pixels = vec![
            255u8;
            (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(4)
        ];
        let image = NativeImage::from_rep(Representation {
            scale: 1.0,
            width,
            height,
            rgba: pixels.into(),
        });
        Some(match rect {
            Some(r) => image.crop(r.x, r.y, r.width, r.height),
            None => image,
        })
    }
}

#[cfg(test)]
mod lifetime_tests {
    use super::*;

    fn open(state: &mut State, window: WindowId, contents: ContentsId) {
        state.apply(
            ToShell::CreateWindow {
                window,
                contents,
                options: WindowOptions::default(),
            },
            &Display::default(),
        );
        state.pages.entry(contents).or_default().wants_frame = true;
    }

    fn send(state: &mut State, window: WindowId, op: WindowOp) -> Outcome {
        state.apply(ToShell::Window { window, op }, &Display::default())
    }

    #[test]
    fn cli_releases_a_page_only_after_the_last_confirmed_close() {
        let mut state = State {
            live_only: true,
            ..State::default()
        };
        open(&mut state, 1, 10);
        open(&mut state, 2, 10);
        state.inspectors.push(10);
        send(&mut state, 1, WindowOp::Destroy);
        assert!(!state.windows.contains_key(&1));
        assert_eq!(state.inspectors, [10]);
        assert!(matches!(
            send(&mut state, 2, WindowOp::Close).events.as_slice(),
            [FromShell::Window {
                event: WindowEvent::CloseRequested,
                ..
            }]
        ));
        send(&mut state, 2, WindowOp::CloseAnswer { prevented: true });
        assert!(state.pages[&10].wants_frame);
        assert!(matches!(
            send(&mut state, 2, WindowOp::CloseAnswer { prevented: false })
                .events
                .as_slice(),
            [FromShell::Window {
                event: WindowEvent::Closed,
                ..
            }]
        ));
        assert!(send(&mut state, 2, WindowOp::Destroy).events.is_empty());
        assert!(state.pages.is_empty());
        assert!(state.windows.is_empty());
        assert!(state.inspectors.is_empty());
        assert!(state.received.is_empty());
    }

    #[test]
    fn cli_releases_replaced_and_quitting_pages() {
        let mut state = State {
            live_only: true,
            ..State::default()
        };
        open(&mut state, 1, 10);
        open(&mut state, 1, 20);
        assert!(!state.pages.contains_key(&10));
        assert!(state.pages.contains_key(&20));
        state.apply(ToShell::Quit { exit_code: 7 }, &Display::default());
        assert_eq!(state.exit, Some(7));
        assert!(state.pages.is_empty());
        assert!(state.windows.is_empty());
    }

    #[test]
    fn embedded_shell_keeps_closed_window_and_page_history() {
        let mut state = State::default();
        open(&mut state, 1, 10);
        let images = Arc::new(verve_layout::ImageTable::default());
        state.pages.get_mut(&10).unwrap().images = Some(images.clone());
        send(&mut state, 1, WindowOp::Destroy);
        state.apply(ToShell::Quit { exit_code: 0 }, &Display::default());
        assert!(state.windows[&1].shown.closed);
        assert_eq!(state.received.len(), 3);
        assert!(Arc::ptr_eq(
            state.pages[&10].images.as_ref().unwrap(),
            &images
        ));
    }
}

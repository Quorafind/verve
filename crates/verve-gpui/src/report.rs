//! What a window does, as the main process hears of it. The OS says that something changed, not
//! in which order, so a window is looked at ([`Observed`]) and the events are what differs from
//! the last look, in the one order Electron 39.8.10 sends them and the headless shell keeps
//! (`headless/window.rs`): the same sequence whether a person or the app caused the change.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(feature = "browser-components")]
use verve_browser::shell::components::Config;
use verve_electron::Hub;
use verve_electron::ids::{ContentsId, WindowId};
use verve_electron::msg::{FromShell, Rect, ToRendererInput, WindowEvent};

use crate::drag_areas::DragAreas;

/// A window as one look at it finds it. Sizes are in device-independent pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Observed {
    pub visible: bool,
    pub focused: bool,
    pub minimized: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    /// The window with its frame, in screen coordinates.
    pub bounds: Rect,
    /// What the page is drawn in: the window without its frame.
    pub content: (f32, f32),
    pub scale: f32,
}

/// Pushes `on` or `off` when a flag went from `before` to `after`.
fn flip(
    events: &mut Vec<WindowEvent>,
    (before, after): (bool, bool),
    on: WindowEvent,
    off: WindowEvent,
) {
    if before != after {
        events.push(if after { on } else { off });
    }
}

/// The events that took `old` to `new`, in Electron's order: shown or hidden, full screen, minimized
/// or restored, `Resized` then `Moved`, maximized, the scale factor, and focus last. A window that
/// leaves maximized is not `Moved`, though its place changed: Electron says only `Resized`.
pub(crate) fn diff(old: &Observed, new: &Observed) -> Vec<WindowEvent> {
    let mut events = Vec::new();
    let pair = |get: fn(&Observed) -> bool| (get(old), get(new));
    flip(
        &mut events,
        pair(|o| o.visible),
        WindowEvent::Shown,
        WindowEvent::Hidden,
    );
    flip(
        &mut events,
        pair(|o| o.fullscreen),
        WindowEvent::EnterFullScreen,
        WindowEvent::LeaveFullScreen,
    );
    flip(
        &mut events,
        pair(|o| o.minimized),
        WindowEvent::Minimized,
        WindowEvent::Restored,
    );
    let (before, after) = (old.bounds, new.bounds);
    if (before.width, before.height) != (after.width, after.height) {
        events.push(WindowEvent::Resized {
            width: after.width,
            height: after.height,
        });
    }
    // A minimized window is not zoomed to the system, but it is not unmaximized either.
    let unmaximized = old.maximized && !new.maximized;
    let minimizing = new.minimized && !old.minimized;
    if (before.x, before.y) != (after.x, after.y) && !unmaximized {
        events.push(WindowEvent::Moved {
            x: after.x,
            y: after.y,
        });
    }
    flip(
        &mut events,
        pair(|o| o.maximized),
        WindowEvent::Maximized,
        WindowEvent::Unmaximized,
    );
    if minimizing && unmaximized {
        events.retain(|event| !matches!(event, WindowEvent::Unmaximized));
    }
    if old.scale != new.scale && old.scale != 0. {
        events.push(WindowEvent::ScaleFactor(new.scale));
    }
    flip(
        &mut events,
        pair(|o| o.focused),
        WindowEvent::Focus,
        WindowEvent::Blur,
    );
    events
}

/// 初次显示（包括创建时隐藏的窗口）没有对应的隐藏输入，不需要等重显。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Resume {
    #[default]
    Idle,
    Hidden(u64),
    Waiting(ResumeFrame),
    Ready(ResumeFrame),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResumeFrame {
    generation: u64,
    serial: u64,
    pub deadline: Instant,
}

impl Resume {
    fn visibility(self, visible: bool, generation: u64, serial: u64, throttled: bool) -> Self {
        if !throttled || serial == 0 {
            Self::Idle
        } else if !visible {
            Self::Hidden(generation)
        } else if self == Self::Hidden(generation) {
            Self::Waiting(ResumeFrame {
                generation,
                serial,
                deadline: Instant::now() + Duration::from_secs(2),
            })
        } else {
            Self::Idle
        }
    }

    fn submitted(self, generation: u64, applied: u64) -> Self {
        match self {
            Self::Waiting(frame) if frame.generation == generation && applied >= frame.serial => {
                Self::Ready(frame)
            }
            _ => self,
        }
    }

    pub fn waiting(self, generation: u64, now: Instant) -> Option<ResumeFrame> {
        match self {
            Self::Waiting(frame) if frame.generation == generation && now < frame.deadline => {
                Some(frame)
            }
            _ => None,
        }
    }
}

/// One window's reports to the main process, and to the page under it.
pub(crate) struct Reporter {
    hub: Arc<Hub>,
    id: WindowId,
    contents: ContentsId,
    last: Cell<Observed>,
    closed: Cell<bool>,
    painted: Cell<bool>,
    resume: Cell<Resume>,
    pub drag: DragAreas,
    #[cfg(feature = "browser-components")]
    layout: std::cell::RefCell<Option<Config>>,
    #[cfg(feature = "browser-components")]
    page_size: Cell<(f32, f32)>,
}

impl Reporter {
    /// The reporter of window `id` as `first` finds it: what is already so is not reported.
    pub fn new(
        hub: Arc<Hub>,
        id: WindowId,
        contents: ContentsId,
        first: Observed,
        drag: DragAreas,
    ) -> Rc<Self> {
        Rc::new(Self {
            hub,
            id,
            contents,
            last: Cell::new(first),
            closed: Cell::new(false),
            painted: Cell::new(false),
            resume: Cell::default(),
            drag,
            #[cfg(feature = "browser-components")]
            layout: Default::default(),
            #[cfg(feature = "browser-components")]
            page_size: Cell::new(first.content),
        })
    }

    /// Looks at the window again: what is new is told to the page first and the main process after.
    pub fn sync(&self, mut now: Observed) {
        if self.closed.get() {
            return;
        }
        let old = self.last.get();
        if now.minimized {
            // A minimized window has no place on the screen: it keeps the one it had.
            (now.bounds, now.content) = (old.bounds, old.content);
        }
        if old == now {
            return;
        }
        self.last.set(now);
        self.page_change(Some(old), now);
        for event in diff(&old, &now) {
            self.say(event);
        }
    }

    /// Tells the main process `event`, unless the window is closed.
    pub fn say(&self, event: WindowEvent) {
        if !self.closed.get() {
            self.hub.from_shell(FromShell::Window {
                window: self.id,
                event,
            });
        }
    }

    /// The window is gone: said once, and nothing after it.
    pub fn close(&self) {
        self.resume.set(Resume::Idle);
        if !self.closed.replace(true) {
            self.hub.from_shell(FromShell::Window {
                window: self.id,
                event: WindowEvent::Closed,
            });
        }
    }

    /// The window is complete, as `first` finds it: nothing in it is news, but the page is told
    /// what it needs to know to draw.
    pub fn begin(&self, first: Observed) {
        self.last.set(first);
        self.page_change(None, first);
    }

    /// 首次视口交给 begin 一并上报，挂载阶段不额外发送一次调整。
    #[cfg(feature = "browser-components")]
    pub fn initial_layout(&self, layout: Option<&Config>) {
        self.layout.replace(layout.cloned());
    }

    /// 组件变化只调整页面视口，主进程继续看到真实窗口的大小和位置。
    #[cfg(feature = "browser-components")]
    pub fn set_layout(&self, layout: Option<&Config>) {
        if self.closed.get() || self.layout.borrow().as_ref() == layout {
            return;
        }
        self.layout.replace(layout.cloned());
        let now = self.last.get();
        self.page_change(Some(now), now);
    }

    fn page_change(&self, before: Option<Observed>, now: Observed) {
        #[cfg(feature = "browser-components")]
        let (before, now) = {
            let before = before.map(|look| Observed {
                content: self.page_size.get(),
                ..look
            });
            let mut next = now;
            let bounds = self.layout.borrow().as_ref().map(|layout| {
                next.content = layout.electron_viewport(now.content);
                let (x, y) = layout.electron_origin(now.content);
                verve_dom::Rect {
                    x,
                    y,
                    width: next.content.0,
                    height: next.content.1,
                }
            });
            self.page_size.set(next.content);
            self.drag.place(bounds);
            (before, next)
        };
        for input in inputs(&before.unwrap_or_default(), &now) {
            #[cfg(feature = "renderer-process")]
            let process_host = self.hub.is_process_host();
            #[cfg(not(feature = "renderer-process"))]
            let process_host = false;
            if let ToRendererInput::Visibility(visible) = &input
                && process_host
            {
                let generation = self.hub.page_generation(self.contents);
                let serial = self
                    .hub
                    .input(self.contents, ToRendererInput::Visibility(*visible));
                let throttled = before.is_some()
                    && self
                        .hub
                        .preferences_of(self.contents)
                        .is_none_or(|p| p.background_throttling)
                    && self.hub.page_generation(self.contents) == generation;
                self.resume.set(
                    self.resume
                        .get()
                        .visibility(*visible, generation, serial, throttled),
                );
                continue;
            }
            self.hub.input(self.contents, input);
        }
    }

    pub fn resume(&self) -> Resume {
        self.resume.get()
    }

    pub fn submitted(&self, generation: u64, applied: u64) {
        if matches!(self.resume.get(), Resume::Waiting(_)) {
            self.resume
                .set(self.resume.get().submitted(generation, applied));
        }
    }

    /// Tells the page under the window something.
    pub fn input(&self, input: ToRendererInput) -> u64 {
        self.hub.input(self.contents, input)
    }

    /// Whether `FirstPaint` was sent.
    pub fn is_painted(&self) -> bool {
        self.painted.get()
    }

    /// A frame was drawn while the window was shown; the first of them is `FirstPaint`.
    pub fn painted(&self) {
        if !self.painted.replace(true) {
            verve_electron::trace::first_present();
            self.say(WindowEvent::FirstPaint);
        }
    }
}

/// The way a key takes to the page: a page whose `webContents` listens to `before-input-event`
/// has the key sent to the main process first, which asks the listeners and passes the key on;
/// any other page gets it at once.
pub(crate) struct KeyRoute {
    hub: Arc<Hub>,
    contents: ContentsId,
    /// The number of the job the last key became: `0` for a key the main process was asked about.
    jobs: Rc<Cell<u64>>,
}

impl KeyRoute {
    pub fn new(hub: Arc<Hub>, contents: ContentsId) -> Self {
        Self {
            hub,
            contents,
            jobs: Rc::new(Cell::new(0)),
        }
    }

    /// Where the job number of what is sent is left.
    pub fn jobs(&self) -> Rc<Cell<u64>> {
        Rc::clone(&self.jobs)
    }

    /// Sends a key where it goes.
    pub fn send(&self, down: bool, key: verve_dom::Key) {
        let contents = self.contents;
        if self.hub.intercepts_keys(contents) {
            self.jobs.set(0);
            self.hub.from_shell(FromShell::KeyForContents {
                contents,
                down,
                key,
            });
        } else {
            let job = self.hub.input(contents, ToRendererInput::Key { down, key });
            self.jobs.set(job);
        }
    }
}

/// What the page under a window is told of a change.
fn inputs(old: &Observed, new: &Observed) -> Vec<ToRendererInput> {
    let mut inputs = Vec::new();
    if (old.content, old.scale) != (new.content, new.scale) {
        inputs.push(ToRendererInput::Viewport {
            width: new.content.0,
            height: new.content.1,
            scale: new.scale,
        });
    }
    let drawn = |look: &Observed| look.visible && !look.minimized;
    if drawn(old) != drawn(new) {
        inputs.push(ToRendererInput::Visibility(drawn(new)));
    }
    if old.focused != new.focused {
        inputs.push(ToRendererInput::Focus(new.focused));
    }
    inputs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_waits_only_for_a_real_throttled_resume() {
        assert_eq!(Resume::Idle.visibility(true, 0, 1, true), Resume::Idle);
        let hidden = Resume::Idle.visibility(false, 0, 2, true);
        assert_eq!(hidden.visibility(true, 0, 0, true), Resume::Idle);
        assert_eq!(hidden.visibility(true, 1, 3, true), Resume::Idle);
        assert_eq!(hidden.visibility(true, 0, 3, false), Resume::Idle);
        assert_eq!(Resume::Idle.visibility(false, 0, 2, false), Resume::Idle);
        assert_eq!(Resume::Idle.visibility(false, 0, 0, true), Resume::Idle);

        let now = Instant::now();
        let waiting = hidden.visibility(true, 0, 3, true);
        let target = waiting.waiting(0, now).unwrap();
        assert_eq!(waiting.submitted(1, 4), waiting);
        assert_eq!(waiting.submitted(0, 2), waiting);
        assert_eq!(waiting.submitted(0, 3), Resume::Ready(target));
        assert_eq!(waiting.submitted(0, 9), Resume::Ready(target));
    }

    #[test]
    fn capture_wait_ends_on_timeout_navigation_or_a_second_hide() {
        let now = Instant::now();
        let waiting = Resume::Idle
            .visibility(false, 4, 1, true)
            .visibility(true, 4, 2, true);
        let target = waiting.waiting(4, now).unwrap();
        assert_eq!(waiting.waiting(4, target.deadline), None);
        assert_eq!(waiting.waiting(5, now), None);
        let hidden = waiting.visibility(false, 4, 3, true);
        assert_eq!(hidden.waiting(4, now), None);
        let again = hidden.visibility(true, 4, 4, true);
        assert_ne!(again.waiting(4, now), Some(target));
        assert_eq!(again.submitted(4, 2), again);
        assert_ne!(again.submitted(4, 4), Resume::Ready(target));
    }

    fn at(x: f32, y: f32, width: f32, height: f32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn shown() -> Observed {
        Observed {
            visible: true,
            focused: true,
            bounds: at(560., 220., 800., 600.),
            content: (784., 561.),
            scale: 1.,
            ..Observed::default()
        }
    }

    fn names(events: Vec<WindowEvent>) -> Vec<String> {
        let name = |event| format!("{event:?}");
        let name = |event| {
            name(event)
                .split([' ', '('])
                .next()
                .unwrap_or("")
                .to_owned()
        };
        events.into_iter().map(name).collect()
    }

    fn after(change: impl Fn(&mut Observed)) -> Vec<String> {
        let mut new = shown();
        change(&mut new);
        names(diff(&shown(), &new))
    }

    #[test]
    fn showing_says_shown_before_focus_and_hiding_hidden_before_blur() {
        let hidden = Observed {
            visible: false,
            focused: false,
            ..shown()
        };
        assert_eq!(names(diff(&hidden, &shown())), ["Shown", "Focus"]);
        assert_eq!(names(diff(&shown(), &hidden)), ["Hidden", "Blur"]);
    }

    #[test]
    fn maximizing_says_resized_moved_then_maximized_and_leaving_it_not_moved() {
        let maximized = Observed {
            maximized: true,
            bounds: at(0., 0., 1920., 1040.),
            ..shown()
        };
        let events = names(diff(&shown(), &maximized));
        assert_eq!(events, ["Resized", "Moved", "Maximized"]);
        let events = names(diff(&maximized, &shown()));
        assert_eq!(events, ["Resized", "Unmaximized"]);
    }

    #[test]
    fn minimizing_a_maximized_window_says_only_minimized_and_restoring_it_maximized() {
        let maximized = Observed {
            maximized: true,
            ..shown()
        };
        let minimized = Observed {
            minimized: true,
            maximized: false,
            focused: false,
            ..shown()
        };
        assert_eq!(names(diff(&maximized, &minimized)), ["Minimized", "Blur"]);
        let restored = Observed {
            maximized: true,
            ..shown()
        };
        let events = names(diff(&minimized, &restored));
        assert_eq!(events, ["Restored", "Maximized", "Focus"]);
    }

    #[test]
    fn minimizing_says_minimized_then_blur_and_restoring_restored_then_focus() {
        let minimized = Observed {
            minimized: true,
            focused: false,
            ..shown()
        };
        assert_eq!(names(diff(&shown(), &minimized)), ["Minimized", "Blur"]);
        assert_eq!(names(diff(&minimized, &shown())), ["Restored", "Focus"]);
    }

    #[test]
    fn full_screen_says_so_before_the_bounds_it_changes() {
        let events = after(|now| {
            now.fullscreen = true;
            now.bounds = at(0., 0., 1920., 1080.);
        });
        assert_eq!(events, ["EnterFullScreen", "Resized", "Moved"]);
        let full = Observed {
            fullscreen: true,
            bounds: at(0., 0., 1920., 1080.),
            ..shown()
        };
        let events = names(diff(&full, &shown()));
        assert_eq!(events, ["LeaveFullScreen", "Resized", "Moved"]);
    }

    #[test]
    fn a_new_scale_factor_is_told_and_a_window_that_did_not_change_says_nothing() {
        assert_eq!(after(|now| now.scale = 1.5), ["ScaleFactor"]);
        assert!(after(|_| {}).is_empty());
    }

    #[test]
    fn a_minimized_window_keeps_the_place_it_had() {
        let options = verve_electron::ElectronOptions {
            app_path: ".".into(),
            dark: false,
        };
        let reporter = Reporter::new(Hub::new(options), 1, 1, shown(), DragAreas::new(|_| {}));
        let minimized = Observed {
            minimized: true,
            bounds: at(-32000., -32000., 160., 28.),
            ..shown()
        };
        reporter.sync(minimized);
        assert_eq!(reporter.last.get().bounds, shown().bounds);
    }

    #[cfg(feature = "browser-components")]
    #[test]
    fn resizing_changes_the_page_without_replacing_the_client_area() {
        use verve_browser::shell::components::{Component, Dock};
        let hub = Hub::new(verve_electron::ElectronOptions {
            app_path: ".".into(),
            dark: false,
        });
        let reporter = Reporter::new(hub, 1, 1, shown(), DragAreas::new(|_| {}));
        let mut layout = Config::default();
        layout.place(Component::Tabs, Dock::Right, None);
        layout.set_visible(Component::TabBar, true);
        reporter.set_layout(Some(&layout));
        let narrow = Observed {
            content: (510., 460.),
            scale: 1.25,
            ..shown()
        };
        for look in [shown(), narrow, shown()] {
            reporter.sync(look);
            assert_eq!(reporter.last.get().content, look.content);
            assert_eq!(
                reporter.page_size.get(),
                layout.electron_viewport(look.content)
            );
        }
        reporter.set_layout(None);
        assert_eq!(reporter.page_size.get(), shown().content);
        assert_eq!(reporter.last.get(), shown());
    }
}

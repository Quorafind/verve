//! macOS and Linux: the window operations GPUI has an API for, and on macOS the `NSWindow` calls
//! of [`super::macos`]. What neither does (on Linux showing and hiding a made window, limits,
//! opacity, the taskbar; on macOS disabling a window) is listed in P34's status.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

use gpui::{App, AsyncApp, Window};
use verve_electron::msg::{Display, Rect, WindowOp, WindowOptions};

use super::Target;
#[cfg(target_os = "macos")]
use super::macos;
use crate::report::Observed;

/// One window, by GPUI's handle.
pub(crate) struct Native {
    target: Target,
    cx: RefCell<AsyncApp>,
    /// The window this one is a child of, which it is attached to while it is shown.
    #[cfg(target_os = "macos")]
    owner: Cell<Option<isize>>,
    /// The bounce of the Dock icon that `flashFrame` asked for.
    #[cfg(target_os = "macos")]
    flashing: Cell<Option<isize>>,
    /// What listens to the window's notifications, for as long as the window is there.
    #[cfg(target_os = "macos")]
    watcher: RefCell<Option<objc2::rc::Retained<macos::Watcher>>>,
    /// Whether the window floats above others, which adopting it by a parent undoes.
    on_top: Cell<bool>,
    /// The last look, which GPUI's observers keep current.
    seen: Rc<Cell<Observed>>,
    /// Whether the app has shown the window: GPUI's own `is_visible` says whether a frame can be
    /// seen (a covered window, one on another Space), not whether the window is shown.
    shown: Cell<bool>,
}

impl Native {
    pub fn attach(
        target: Target,
        options: &WindowOptions,
        owner: Option<&Native>,
        cx: &AsyncApp,
    ) -> Rc<Self> {
        #[cfg(target_os = "macos")]
        {
            macos::hide_traffic_lights(target.raw, options);
            macos::limit(target.raw, options.min_size, options.max_size);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (options, owner);
        let native = Rc::new(Self {
            #[cfg(target_os = "macos")]
            owner: Cell::new(owner.map(|owner| owner.target.raw)),
            #[cfg(target_os = "macos")]
            flashing: Cell::new(None),
            #[cfg(target_os = "macos")]
            watcher: RefCell::default(),
            on_top: Cell::new(false),
            target,
            cx: RefCell::new(cx.clone()),
            seen: Rc::new(Cell::new(Observed::default())),
            shown: Cell::new(false),
        });
        native.run(|_| {});
        native
    }

    /// A look at `window` through what GPUI says of it, with the frame AppKit has for it on macOS:
    /// GPUI counts from the corner of the window's own display there.
    fn look(&self, window: &Window) -> Observed {
        let bounds = rect_of(window.bounds());
        #[cfg(target_os = "macos")]
        let bounds = macos::frame(self.target.raw).unwrap_or(bounds);
        let content = window.viewport_size();
        Observed {
            visible: self.shown.get(),
            focused: window.is_window_active(),
            minimized: self.minimized(),
            maximized: window.is_maximized(),
            fullscreen: window.is_fullscreen(),
            bounds,
            content: (f32::from(content.width), f32::from(content.height)),
            scale: window.scale_factor(),
        }
    }

    /// Whether the system has the window in the Dock (macOS) or minimized.
    fn minimized(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            macos::is_miniaturized(self.target.raw)
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Runs `job` on the window, outside any update of it.
    fn run<R>(&self, job: impl FnOnce(&mut Window) -> R) -> Option<R> {
        use gpui::AppContext as _;
        let mut cx = self.cx.borrow_mut();
        let done = cx.update_window(self.target.any, |_, window, _| {
            let done = job(window);
            self.seen.set(self.look(window));
            done
        });
        done.ok()
    }

    pub fn handle(&self) -> u64 {
        self.target.raw as u64
    }

    /// Calls `changed` once the look is up to date again after AppKit says the window changed. It
    /// waits for the next turn of the run loop: the change may come while GPUI holds the app.
    #[cfg(target_os = "macos")]
    pub fn watch(self: &Rc<Self>, changed: Rc<dyn Fn()>) {
        let native = Rc::downgrade(self);
        let cx = self.cx.borrow().clone();
        let watcher = macos::watch(
            self.target.raw,
            Box::new(move || {
                let (native, changed) = (native.clone(), Rc::clone(&changed));
                cx.spawn(async move |_| {
                    if let Some(native) = native.upgrade() {
                        native.run(|_| {});
                        changed();
                    }
                })
                .detach();
            }),
        );
        self.watcher.replace(watcher);
    }

    /// A Linux window's observers are told nothing a draw does not: the frame a change makes is
    /// the look, which the draw reports.
    #[cfg(not(target_os = "macos"))]
    pub fn watch(&self, _: Rc<dyn Fn()>) {}

    /// The look a frame of `window` finds.
    pub fn looked(&self, window: &Window) -> Option<Observed> {
        let now = self.look(window);
        self.seen.set(now);
        Some(now)
    }

    pub fn observe(&self) -> Observed {
        self.seen.get()
    }

    /// The visible area of the display the window is on, or else the window's own bounds.
    pub fn work_area(&self) -> Rect {
        #[cfg(target_os = "macos")]
        if let Some(area) = macos::work_area(self.target.raw) {
            return area;
        }
        let mut cx = self.cx.borrow_mut();
        let area = gpui::AppContext::update_window(&mut *cx, self.target.any, |_, window, cx| {
            window
                .display(cx)
                .map(|display| rect_of(display.visible_bounds()))
        });
        area.ok().flatten().unwrap_or(self.seen.get().bounds)
    }

    pub fn show(&self, activate: bool) {
        self.shown.set(true);
        // Show is told at once: `seen` is read by the sync that follows this call.
        self.run(|_| {});
        #[cfg(target_os = "macos")]
        {
            macos::set_shown(self.target.raw, true, activate);
            // A child follows its parent only while it is shown (adopting a hidden one would
            // show it), and being adopted resets the level, so that is put back.
            self.follow_owner();
        }
        #[cfg(not(target_os = "macos"))]
        let _ = activate;
    }

    pub fn hide(&self) {
        self.shown.set(false);
        self.run(|_| {});
        #[cfg(target_os = "macos")]
        {
            if let Some(owner) = self.owner.get() {
                macos::detach(owner, self.target.raw);
            }
            macos::set_shown(self.target.raw, false, false);
        }
    }

    pub fn focus(&self) {
        self.run(|window| window.activate_window());
    }

    pub fn blur(&self) {
        #[cfg(target_os = "macos")]
        macos::send_back(self.target.raw);
    }

    /// Goes in front of `owner` from now on, or of no window.
    pub fn set_owner(&self, owner: Option<&Native>) {
        #[cfg(target_os = "macos")]
        {
            let owner = owner.map(|owner| owner.target.raw);
            if let Some(old) = self.owner.replace(owner) {
                macos::detach(old, self.target.raw);
            }
            if self.shown.get() {
                self.follow_owner();
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = owner;
    }

    /// The system keeps the shown window in front of its owner, at the level it had.
    #[cfg(target_os = "macos")]
    fn follow_owner(&self) {
        if let Some(owner) = self.owner.get() {
            macos::adopt(owner, self.target.raw);
            macos::set_always_on_top(self.target.raw, self.on_top.get());
        }
    }

    /// Does an operation that is only a property of the system's window.
    #[cfg(target_os = "macos")]
    pub fn set_property(&self, op: WindowOp) {
        let view = self.target.raw;
        match op {
            WindowOp::SetMovable(on) => macos::set_movable(view, on),
            WindowOp::SetMinimizable(on) => macos::set_minimizable(view, on),
            WindowOp::SetMaximizable(on) => macos::set_maximizable(view, on),
            WindowOp::MoveTop if self.shown.get() => macos::bring_front(view),
            WindowOp::SetFullScreenable(on) => macos::set_fullscreenable(view, on),
            WindowOp::SetHasShadow(on) => macos::set_has_shadow(view, on),
            WindowOp::SetVisibleOnAllWorkspaces(on) => macos::set_on_all_spaces(view, on),
            WindowOp::SetContentProtection(on) => macos::set_protected(view, on),
            WindowOp::SetAspectRatio(ratio) => macos::set_aspect_ratio(view, ratio),
            WindowOp::SetDocumentEdited(edited) => macos::set_document_edited(view, edited),
            WindowOp::SetRepresentedFilename(path) => macos::set_represented_file(view, &path),
            WindowOp::SetHiddenInMissionControl(on) => {
                macos::set_hidden_in_mission_control(view, on);
            }
            WindowOp::SetWindowButtonVisibility(on) => macos::show_traffic_lights(view, on),
            WindowOp::SetWindowButtonPosition(at) => {
                let (x, y) = at.unwrap_or(crate::window::TRAFFIC_LIGHTS);
                self.run(|window| {
                    window.set_traffic_light_position(gpui::point(gpui::px(x), gpui::px(y)));
                });
            }
            _ => {}
        }
    }

    /// Linux's windows have none of these that GPUI could set.
    #[cfg(not(target_os = "macos"))]
    pub fn set_property(&self, _: WindowOp) {}

    pub fn minimize(&self) {
        self.run(|window| window.minimize_window());
    }

    pub fn maximize(&self) {
        self.run(|window| (!window.is_maximized()).then(|| window.zoom_window()));
    }

    pub fn restore(&self) {
        #[cfg(target_os = "macos")]
        if self.minimized() {
            macos::deminiaturize(self.target.raw);
            self.run(|_| {});
            return;
        }
        self.run(|window| window.is_maximized().then(|| window.zoom_window()));
    }

    pub fn place(&self, bounds: Rect) {
        #[cfg(target_os = "macos")]
        {
            macos::place(self.target.raw, bounds);
            self.run(|_| {});
        }
        #[cfg(not(target_os = "macos"))]
        self.run(|window| {
            window.resize(gpui::size(gpui::px(bounds.width), gpui::px(bounds.height)))
        });
    }

    pub fn limit(&self, min: Option<(f32, f32)>, max: Option<(f32, f32)>) {
        #[cfg(target_os = "macos")]
        macos::limit(self.target.raw, min, max);
        #[cfg(not(target_os = "macos"))]
        let _ = (min, max);
    }

    pub fn set_resizable(&self, on: bool) {
        #[cfg(target_os = "macos")]
        macos::set_resizable(self.target.raw, on);
        #[cfg(not(target_os = "macos"))]
        let _ = on;
    }

    pub fn set_closable(&self, on: bool) {
        #[cfg(target_os = "macos")]
        macos::set_closable(self.target.raw, on);
        #[cfg(not(target_os = "macos"))]
        let _ = on;
    }

    pub fn set_enabled(&self, _: bool) {}

    pub fn set_always_on_top(&self, on: bool) {
        self.on_top.set(on);
        #[cfg(target_os = "macos")]
        macos::set_always_on_top(self.target.raw, on);
        #[cfg(not(target_os = "macos"))]
        let _ = on;
    }

    pub fn set_opacity(&self, opacity: f64) {
        #[cfg(target_os = "macos")]
        macos::set_opacity(self.target.raw, opacity);
        #[cfg(not(target_os = "macos"))]
        let _ = opacity;
    }

    pub fn set_ignore_mouse(&self, ignore: bool) {
        #[cfg(target_os = "macos")]
        macos::set_ignore_mouse(self.target.raw, ignore);
        #[cfg(not(target_os = "macos"))]
        let _ = ignore;
    }

    pub fn set_skip_taskbar(&self, _: bool) {}

    pub fn set_title(&self, title: &str) {
        self.run(|window| window.set_window_title(title));
    }

    /// The progress a window makes is shown on the app's icon in the Dock.
    pub fn set_progress(&self, progress: f64) {
        #[cfg(target_os = "macos")]
        if crate::native::touches_desktop() {
            use verve_browser_components::dock::{Progress, set_progress};
            set_progress(match progress {
                none if none < 0. => Progress::None,
                part if part <= 1. => Progress::Part(part),
                _ => Progress::Unknown,
            });
        }
        #[cfg(not(target_os = "macos"))]
        let _ = progress;
    }

    /// Asks for attention: the Dock icon bounces, once, unless the app is in front.
    pub fn flash(&self, on: bool) {
        #[cfg(target_os = "macos")]
        if crate::native::touches_desktop() {
            use verve_browser_components::dock::{bounce, cancel_bounce};
            let asked = if on { bounce(false) } else { None };
            if let Some(before) = self.flashing.replace(asked) {
                cancel_bounce(before);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = on;
    }

    pub fn set_icon(&self, _: &Path) {}

    pub fn set_fullscreen(&self, on: bool) {
        self.run(|window| (window.is_fullscreen() != on).then(|| window.toggle_fullscreen()));
    }

    pub fn release(&self) {}

    pub fn on_destroy(&self, _: Rc<dyn Fn()>) {}

    /// Only Windows answers the system where the window is dragged by.
    pub fn set_drag_area(&self, _: Vec<Rect>) {}
}

fn rect_of(bounds: gpui::Bounds<gpui::Pixels>) -> Rect {
    Rect {
        x: f32::from(bounds.origin.x),
        y: f32::from(bounds.origin.y),
        width: f32::from(bounds.size.width),
        height: f32::from(bounds.size.height),
    }
}

/// The displays the system has now. It takes the `App` itself: the shell asks while GPUI starts, with
/// the `App` already borrowed, where an `AsyncApp` would borrow it again and end the process.
#[cfg_attr(target_os = "macos", allow(unused_variables))]
pub(crate) fn displays(cx: &App) -> Vec<Display> {
    #[cfg(target_os = "macos")]
    return macos::displays();
    #[cfg(not(target_os = "macos"))]
    gpui_displays(cx)
}

#[cfg(not(target_os = "macos"))]
fn gpui_displays(cx: &App) -> Vec<Display> {
    let primary = cx.primary_display().map(|display| display.id());
    cx.displays()
        .into_iter()
        .map(|display| Display {
            id: u64::from(display.id()) as u32,
            bounds: rect_of(display.bounds()),
            work_area: rect_of(display.visible_bounds()),
            scale_factor: 1.,
            primary: Some(display.id()) == primary,
        })
        .collect()
}

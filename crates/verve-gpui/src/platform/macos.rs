//! macOS: the `NSWindow` calls GPUI leaves out, on the window of the GPUI view, the displays, and
//! how the app ends. Everything here runs on the main thread, which is where the shell's task runs.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplicationTerminateReply, NSFloatingWindowLevel, NSNormalWindowLevel, NSScreen, NSView,
    NSWindow, NSWindowButton, NSWindowCollectionBehavior, NSWindowDidBecomeKeyNotification,
    NSWindowDidDeminiaturizeNotification, NSWindowDidEnterFullScreenNotification,
    NSWindowDidExitFullScreenNotification, NSWindowDidMiniaturizeNotification,
    NSWindowDidMoveNotification, NSWindowDidResignKeyNotification, NSWindowOrderingMode,
    NSWindowSharingType, NSWindowStyleMask,
};
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleEventManager, NSNotification, NSNotificationCenter, NSNumber,
    NSObject, NSPoint, NSRect, NSSize, NSString, ns_string,
};
use verve_electron::Extents;
use verve_electron::msg::{Display, Rect, WindowOptions};

/// A rectangle of AppKit, whose y grows upwards from the bottom of the primary display, in
/// Electron's coordinates, whose y grows downwards from that display's top; `height` is the
/// primary display's.
fn from_appkit(area: NSRect, height: f64) -> Rect {
    Rect {
        x: area.origin.x as f32,
        y: (height - area.origin.y - area.size.height) as f32,
        width: area.size.width as f32,
        height: area.size.height as f32,
    }
}

/// [`from_appkit`] the other way.
fn to_appkit(area: Rect, height: f64) -> NSRect {
    let size = NSSize::new(area.width.into(), area.height.into());
    let y = height - f64::from(area.y) - size.height;
    NSRect::new(NSPoint::new(area.x.into(), y), size)
}

/// The height of the primary display, which is the first `NSScreen`.
fn primary_height() -> Option<f64> {
    let screens = NSScreen::screens(MainThreadMarker::new()?);
    Some(screens.firstObject()?.frame().size.height)
}

/// The displays, the primary one first. `NSScreen` still lists a display that sleeps, which the
/// list of active displays leaves out: an app started then would find no display to open on.
pub(super) fn displays() -> Vec<Display> {
    let (Some(main), Some(height)) = (MainThreadMarker::new(), primary_height()) else {
        return Vec::new();
    };
    let number = ns_string!("NSScreenNumber");
    let screens = NSScreen::screens(main);
    (screens.iter().enumerate())
        .map(|(index, screen)| {
            let id = screen.deviceDescription().objectForKey(number);
            let id = id.and_then(|id| id.downcast::<NSNumber>().ok());
            Display {
                id: id.map_or(0, |id| id.unsignedIntValue()),
                bounds: from_appkit(screen.frame(), height),
                work_area: from_appkit(screen.visibleFrame(), height),
                scale_factor: screen.backingScaleFactor() as f32,
                primary: index == 0,
            }
        })
        .collect()
}

/// The `NSWindow` of the `NSView` GPUI gave out (`Target::raw`).
fn window(view: isize) -> Option<Retained<NSWindow>> {
    // SAFETY: `view` is the content view of a live GPUI window, which `Target::of` read.
    let view = unsafe { (view as *const NSView).as_ref()? };
    view.window()
}

/// Shows the window, key if `activate`, or hides it.
pub(super) fn set_shown(view: isize, shown: bool, activate: bool) {
    let Some(window) = window(view) else { return };
    match (shown, activate) {
        (false, _) => window.orderOut(None),
        (true, true) => window.makeKeyAndOrderFront(None),
        (true, false) => window.orderFront(None),
    }
}

/// Where the window's frame is.
pub(super) fn frame(view: isize) -> Option<Rect> {
    Some(from_appkit(window(view)?.frame(), primary_height()?))
}

/// The area the system leaves to windows on the display the window is on.
pub(super) fn work_area(view: isize) -> Option<Rect> {
    let screen = window(view)?.screen()?;
    Some(from_appkit(screen.visibleFrame(), primary_height()?))
}

/// Puts the window's frame at `bounds`, held within its limits.
pub(super) fn place(view: isize, bounds: Rect) {
    let (Some(window), Some(height)) = (window(view), primary_height()) else {
        return;
    };
    let (min, max) = (window.minSize(), window.maxSize());
    let held = |side: f32, min: f64, max: f64| f64::from(side).min(max).max(min) as f32;
    let bounds = Rect {
        width: held(bounds.width, min.width, max.width),
        height: held(bounds.height, min.height, max.height),
        ..bounds
    };
    window.setFrame_display(to_appkit(bounds, height), true);
}

/// Takes the window out of the Dock.
pub(super) fn deminiaturize(view: isize) {
    if let Some(window) = window(view) {
        window.deminiaturize(None);
    }
}

/// Lets the mouse through the window to what is behind it.
pub(super) fn set_ignore_mouse(view: isize, ignore: bool) {
    if let Some(window) = window(view) {
        window.setIgnoresMouseEvents(ignore);
    }
}

pub(super) fn set_resizable(view: isize, on: bool) {
    set_style(view, NSWindowStyleMask::Resizable, on);
}

pub(super) fn set_closable(view: isize, on: bool) {
    set_style(view, NSWindowStyleMask::Closable, on);
}

pub(super) fn set_minimizable(view: isize, on: bool) {
    set_style(view, NSWindowStyleMask::Miniaturizable, on);
}

/// Whether the zoom button works.
pub(super) fn set_maximizable(view: isize, on: bool) {
    let button =
        window(view).and_then(|window| window.standardWindowButton(NSWindowButton::ZoomButton));
    if let Some(button) = button {
        button.setEnabled(on);
    }
}

pub(super) fn set_movable(view: isize, on: bool) {
    if let Some(window) = window(view) {
        window.setMovable(on);
    }
}

pub(super) fn set_has_shadow(view: isize, on: bool) {
    if let Some(window) = window(view) {
        window.setHasShadow(on);
    }
}

/// How the window goes with Spaces and Mission Control.
fn set_behavior(view: isize, behavior: NSWindowCollectionBehavior, on: bool) {
    if let Some(window) = window(view) {
        let mut all = window.collectionBehavior();
        all.set(behavior, on);
        window.setCollectionBehavior(all);
    }
}

/// Whether the green button and `toggleFullScreen:` take the window full screen.
pub(super) fn set_fullscreenable(view: isize, on: bool) {
    set_behavior(view, NSWindowCollectionBehavior::FullScreenPrimary, on);
    set_behavior(view, NSWindowCollectionBehavior::FullScreenNone, !on);
}

pub(super) fn set_on_all_spaces(view: isize, on: bool) {
    set_behavior(view, NSWindowCollectionBehavior::CanJoinAllSpaces, on);
}

pub(super) fn set_hidden_in_mission_control(view: isize, on: bool) {
    set_behavior(view, NSWindowCollectionBehavior::Transient, on);
}

/// Leaves the window out of pictures and recordings of the screen.
pub(super) fn set_protected(view: isize, on: bool) {
    if let Some(window) = window(view) {
        window.setSharingType(if on {
            NSWindowSharingType::None
        } else {
            NSWindowSharingType::ReadOnly
        });
    }
}

/// The sides a person's resizing keeps the window to; 0 lets go of them.
pub(super) fn set_aspect_ratio(view: isize, ratio: f64) {
    let Some(window) = window(view) else { return };
    if ratio > 0. {
        window.setAspectRatio(NSSize::new(ratio, 1.));
    } else {
        // An increment of one point is what a window without a ratio has; it takes the ratio away.
        window.setResizeIncrements(NSSize::new(1., 1.));
    }
}

pub(super) fn set_document_edited(view: isize, edited: bool) {
    if let Some(window) = window(view) {
        window.setDocumentEdited(edited);
    }
}

pub(super) fn set_represented_file(view: isize, path: &str) {
    if let Some(window) = window(view) {
        window.setRepresentedFilename(&NSString::from_str(path));
    }
}

/// Takes the focus from the window: it goes behind the others, as in Electron.
pub(super) fn send_back(view: isize) {
    if let Some(window) = window(view).filter(|window| window.isVisible()) {
        window.orderOut(None);
        window.orderBack(None);
    }
}

/// Puts the window in front of the others without the focus.
pub(super) fn bring_front(view: isize) {
    if let Some(window) = window(view) {
        window.orderFrontRegardless();
    }
}

fn set_style(view: isize, style: NSWindowStyleMask, on: bool) {
    if let Some(window) = window(view) {
        let mut mask = window.styleMask();
        mask.set(style, on);
        window.setStyleMask(mask);
    }
}

/// Floats the window above the others, or puts it back.
pub(super) fn set_always_on_top(view: isize, on: bool) {
    if let Some(window) = window(view) {
        window.setLevel(if on {
            NSFloatingWindowLevel
        } else {
            NSNormalWindowLevel
        });
    }
}

pub(super) fn set_opacity(view: isize, opacity: f64) {
    if let Some(window) = window(view) {
        window.setAlphaValue(opacity.clamp(0., 1.));
    }
}

/// The smallest and largest the window may be, as `NSWindow` has them (0 is no limit for a maximum).
pub(super) fn limit(view: isize, min: Option<(f32, f32)>, max: Option<(f32, f32)>) {
    let Some(window) = window(view) else { return };
    if let Some((width, height)) = min {
        window.setMinSize(NSSize::new(width.into(), height.into()));
    }
    if let Some((width, height)) = max {
        let unlimited = f64::from(f32::MAX);
        let side = |value: f32| {
            if value > 0. {
                f64::from(value)
            } else {
                unlimited
            }
        };
        window.setMaxSize(NSSize::new(side(width), side(height)));
    }
}

/// Makes `child` follow `parent` in front of it, as a child window does.
pub(super) fn adopt(parent: isize, child: isize) {
    if let (Some(parent), Some(child)) = (window(parent), window(child)) {
        // SAFETY: both are live windows of this process, and `Above` is a valid ordering.
        unsafe { parent.addChildWindow_ordered(&child, NSWindowOrderingMode::Above) };
    }
}

/// Lets `child` go its own way from `parent`.
pub(super) fn detach(parent: isize, child: isize) {
    if let (Some(parent), Some(child)) = (window(parent), window(child)) {
        parent.removeChildWindow(&child);
    }
}

/// The traffic lights of a window that has no frame are not wanted.
pub(super) fn hide_traffic_lights(view: isize, options: &WindowOptions) {
    if !options.frame {
        show_traffic_lights(view, false);
    }
}

pub(super) fn show_traffic_lights(view: isize, shown: bool) {
    let Some(window) = window(view) else { return };
    for button in [
        NSWindowButton::CloseButton,
        NSWindowButton::MiniaturizeButton,
        NSWindowButton::ZoomButton,
    ] {
        if let Some(button) = window.standardWindowButton(button) {
            button.setHidden(!shown);
        }
    }
}

/// What the title bar takes of a window, which differs between versions of macOS.
pub(crate) fn window_frame() -> Extents {
    let content = NSRect::new(NSPoint::new(0., 0.), NSSize::new(400., 300.));
    let Some(main) = MainThreadMarker::new() else {
        return Extents::default();
    };
    let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Resizable;
    let frame = NSWindow::frameRectForContentRect_styleMask(content, style, main);
    let (left, bottom) = (-frame.origin.x, -frame.origin.y);
    Extents {
        left: left as f32,
        top: (frame.size.height - content.size.height - bottom) as f32,
        right: (frame.size.width - content.size.width - left) as f32,
        bottom: bottom as f32,
    }
}

define_class!(
    /// Calls its closure for each notification it is told of.
    // SAFETY: `NSObject` has no requirements of a subclass, and this one has no `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Box<dyn Fn()>]
    pub(super) struct Watcher;

    impl Watcher {
        // SAFETY: a notification's method takes the `NSNotification` and answers nothing.
        #[unsafe(method(changed:))]
        fn changed(&self, _: &NSNotification) {
            (self.ivars())();
        }
    }
);

/// Calls `changed` when the window goes into the Dock or full screen or comes back, moves, or gets
/// or loses the keyboard: a frame says none of it for a window that is not drawn. The system stops
/// calling once the watcher is dropped.
pub(super) fn watch(view: isize, changed: Box<dyn Fn()>) -> Option<Retained<Watcher>> {
    let (main, window) = (MainThreadMarker::new()?, window(view)?);
    let watcher = Watcher::alloc(main).set_ivars(changed);
    // SAFETY: `NSObject`'s `init` takes nothing and may be called on this new object.
    let watcher: Retained<Watcher> = unsafe { msg_send![super(watcher), init] };
    let center = NSNotificationCenter::defaultCenter();
    // SAFETY: AppKit's notification names are constants of the framework.
    let names = unsafe {
        [
            NSWindowDidMiniaturizeNotification,
            NSWindowDidDeminiaturizeNotification,
            NSWindowDidMoveNotification,
            NSWindowDidEnterFullScreenNotification,
            NSWindowDidExitFullScreenNotification,
            NSWindowDidBecomeKeyNotification,
            NSWindowDidResignKeyNotification,
        ]
    };
    for name in names {
        // SAFETY: `changed:` is the watcher's own method, and the window is the notification's
        // sender, which is only compared.
        unsafe {
            center.addObserver_selector_name_object(
                &watcher,
                sel!(changed:),
                Some(name),
                Some(&window),
            );
        }
    }
    Some(watcher)
}

/// Whether the window is in the Dock.
pub(super) fn is_miniaturized(view: isize) -> bool {
    window(view).is_some_and(|window| window.isMiniaturized())
}

/// Whether the shell itself has asked the app to end.
static LEAVING: AtomicBool = AtomicBool::new(false);
/// Tells the main process that a person or the system wants the app to quit.
static ASK_TO_QUIT: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

/// Ends the app: `terminate:`, which calls GPUI's quit observers and then `exit`.
pub(super) fn quit(cx: &gpui::App) {
    LEAVING.store(true, Ordering::SeqCst);
    cx.quit();
}

pub(crate) fn leaving() -> bool {
    LEAVING.load(Ordering::SeqCst)
}

/// Makes a quit that did not come from the main process (the Dock's menu, an Apple event) ask it
/// first through `ask`, as Electron does: `before-quit` and a window's `close` may refuse. AppKit
/// looks at what the delegate answers when it is set, so this comes before the application runs.
pub(crate) fn ask_before_quitting(ask: impl Fn() + Send + Sync + 'static) {
    if ASK_TO_QUIT.set(Box::new(ask)).is_err() {
        return;
    }
    let Some(delegate) = AnyClass::get(c"GPUIApplicationDelegate") else {
        return;
    };
    let answer: extern "C-unwind" fn(_, _, _) -> _ = should_terminate;
    // SAFETY: the class is registered for the life of the process and does not have the method;
    // the function has the type AppKit calls `applicationShouldTerminate:` with, which the type
    // string (an `NSUInteger` for an object, a selector and an object) says.
    unsafe {
        let answer = std::mem::transmute::<
            extern "C-unwind" fn(
                *mut AnyObject,
                Sel,
                *mut AnyObject,
            ) -> NSApplicationTerminateReply,
            Imp,
        >(answer);
        objc2::ffi::class_addMethod(
            std::ptr::from_ref(delegate).cast_mut(),
            sel!(applicationShouldTerminate:),
            answer,
            c"Q@:@".as_ptr(),
        );
    }
}

extern "C-unwind" fn should_terminate(
    _: *mut AnyObject,
    _: Sel,
    _: *mut AnyObject,
) -> NSApplicationTerminateReply {
    match ASK_TO_QUIT.get() {
        Some(ask) if !leaving() && !session_ends() => {
            ask();
            NSApplicationTerminateReply::TerminateCancel
        }
        _ => NSApplicationTerminateReply::TerminateNow,
    }
}

/// Whether the quit now asked for is part of a log out, restart or shutdown, which a refusal would
/// cancel. The system says so in the reason (`why?`) of its Apple event.
fn session_ends() -> bool {
    let code = |name: &[u8; 4]| u32::from_be_bytes(*name);
    let event = NSAppleEventManager::sharedAppleEventManager().currentAppleEvent();
    let reason = event.and_then(|event| {
        // SAFETY: the method takes an `AEKeyword`, a `u32`, and answers a descriptor or nil.
        let reason: Option<Retained<NSAppleEventDescriptor>> =
            unsafe { msg_send![&*event, attributeDescriptorForKeyword: code(b"why?")] };
        reason
    });
    reason.is_some_and(|reason| {
        let reason = reason.typeCodeValue();
        [b"logo", b"rlgo", b"rrst", b"rsdn", b"rest", b"shut"]
            .iter()
            .any(|name| code(name) == reason)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_coordinates_count_from_the_top_of_the_primary_display() {
        // A display above the primary one, and the primary one's area below the menu bar.
        let area =
            |x, y, width, height| NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));
        let above = from_appkit(area(100., 1080., 800., 600.), 1080.);
        assert_eq!(
            (above.x, above.y, above.width, above.height),
            (100., -600., 800., 600.)
        );
        let work = from_appkit(area(0., 57., 1920., 993.), 1080.);
        assert_eq!((work.y, work.height), (30., 993.));
        assert_eq!(to_appkit(work, 1080.), area(0., 57., 1920., 993.));
    }
}

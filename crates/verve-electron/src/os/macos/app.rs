//! What the system knows of this app and what it allows it: whether it is in front, hidden or in
//! the Dock, whether it may see the screen, and when the machine changes its power source.

use std::ffi::c_void;
use std::sync::OnceLock;

use objc2::msg_send;
use objc2::runtime::AnyClass;
use objc2_app_kit::{NSApplicationActivationPolicy, NSEvent, NSRunningApplication};
use objc2_foundation::{NSDictionary, NSNumber, NSString, ns_string};

use super::super::on_desktop;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrustedWithOptions(options: *const NSDictionary<NSString, NSNumber>) -> bool;
}

// The class of a camera's or microphone's permission lives in it.
#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: *const c_void;
    fn CFRunLoopGetMain() -> *const c_void;
    fn CFRunLoopAddSource(run_loop: *const c_void, source: *const c_void, mode: *const c_void);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPSNotificationCreateRunLoopSource(
        changed: extern "C" fn(*mut c_void),
        context: *mut c_void,
    ) -> *const c_void;
}

/// Whether the app is the one in front; `None` for one without a desktop.
pub(crate) fn app_active() -> Option<bool> {
    on_desktop().then(|| NSRunningApplication::currentApplication().isActive())
}

/// Whether the app is hidden; `None` for one without a desktop.
pub(crate) fn app_hidden() -> Option<bool> {
    on_desktop().then(|| NSRunningApplication::currentApplication().isHidden())
}

/// Whether the app has an icon in the Dock, as one without a desktop is said to.
pub(crate) fn app_in_dock() -> bool {
    let policy = || NSRunningApplication::currentApplication().activationPolicy();
    !on_desktop() || policy() == NSApplicationActivationPolicy::Regular
}

/// Whether a swipe with two fingers goes back and forward, as the trackpad's settings say.
pub(crate) fn swipes_between_pages() -> bool {
    NSEvent::isSwipeTrackingFromScrollEventsEnabled()
}

/// Whether the person lets this app control the computer; `ask` opens the settings when not.
pub(crate) fn accessibility_trusted(ask: bool) -> bool {
    let ask = NSNumber::new_bool(ask && on_desktop());
    let key = ns_string!("AXTrustedCheckOptionPrompt");
    let options = NSDictionary::from_slices(&[key], &[&*ask]);
    // SAFETY: the call reads the dictionary, which outlives it.
    unsafe { AXIsProcessTrustedWithOptions(&*options) }
}

/// What the person has said of this app's use of the `microphone`, `camera` or `screen`.
pub(crate) fn media_access(kind: &str) -> Option<&'static str> {
    let media = match kind {
        "microphone" => ns_string!("soun"),
        "camera" => ns_string!("vide"),
        "screen" => {
            // SAFETY: the call takes nothing and asks the person nothing.
            let allowed = unsafe { CGPreflightScreenCaptureAccess() };
            return Some(if allowed { "granted" } else { "denied" });
        }
        _ => return None,
    };
    let device = AnyClass::get(c"AVCaptureDevice")?;
    // SAFETY: the class method takes an `AVMediaType`, a string, and answers an `NSInteger`.
    let status: isize = unsafe { msg_send![device, authorizationStatusForMediaType: media] };
    Some(match status {
        0 => "not-determined",
        1 => "restricted",
        2 => "denied",
        3 => "granted",
        _ => "unknown",
    })
}

/// Calls `changed` on the OS thread whenever the machine's battery or power source says something
/// new. Once: a second listener is not taken.
pub(crate) fn watch_power_source(changed: impl Fn() + Send + Sync + 'static) {
    static CHANGED: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
    extern "C" fn tell(_: *mut c_void) {
        if let Some(changed) = CHANGED.get() {
            changed();
        }
    }
    if CHANGED.set(Box::new(changed)).is_err() {
        return;
    }
    // SAFETY: the callback uses no context; the source is the run loop's from here on, and the
    // main run loop takes one from any thread.
    unsafe {
        let source = IOPSNotificationCreateRunLoopSource(tell, std::ptr::null_mut());
        if !source.is_null() {
            CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopCommonModes);
        }
    }
}

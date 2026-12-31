//! What the main process asks macOS for without a window: the cursor, the user's idle time and
//! power, the accessibility settings, the system colours, the trash.
//!
//! All of it is asked on the main process's own thread, never the OS thread, so only what AppKit
//! and Foundation allow anywhere is used here; the C functions of the frameworks are declared
//! below, as nothing in the graph binds them.

mod app;
mod defaults;
pub(crate) mod notify;
mod plist;

pub(crate) use app::*;
pub(crate) use defaults::*;

use std::ffi::c_void;
use std::sync::Mutex;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSAppearance, NSBeep, NSColor, NSColorSpace, NSWorkspace};
use objc2_foundation::{
    NSDictionary, NSFileManager, NSNumber, NSPoint, NSProcessInfo, NSProcessInfoThermalState,
    NSString, NSURL, ns_string,
};

use super::{Block, SystemColor, on_desktop};

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreate(source: *const c_void) -> *const c_void;
    fn CGEventGetLocation(event: *const c_void) -> NSPoint;
    fn CGEventSourceSecondsSinceLastEventType(state: i32, kind: u32) -> f64;
    fn CGSessionCopyCurrentDictionary() -> *mut NSDictionary<NSString, AnyObject>;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: *const c_void);
    fn CFUserNotificationDisplayAlert(
        timeout: f64,
        flags: usize,
        icon: *const c_void,
        sound: *const c_void,
        localization: *const c_void,
        header: &NSString,
        message: &NSString,
        button: *const c_void,
        alternate: *const c_void,
        other: *const c_void,
        response: *mut usize,
    ) -> i32;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPSCopyPowerSourcesInfo() -> *const c_void;
    fn IOPSGetProvidingPowerSourceType(snapshot: *const c_void) -> *const NSString;
    fn IOPMAssertionCreateWithName(
        kind: &NSString,
        level: u32,
        name: &NSString,
        assertion: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion: u32) -> i32;
}

/// The cursor in screen points, from the top left of the primary display.
pub(crate) fn cursor_position() -> (i32, i32) {
    // SAFETY: a null source is the system's own state; the event is released once read.
    unsafe {
        let event = CGEventCreate(std::ptr::null());
        if event.is_null() {
            return (0, 0);
        }
        let at = CGEventGetLocation(event);
        CFRelease(event);
        (at.x as i32, at.y as i32)
    }
}

/// "Increase contrast" of the accessibility settings.
pub(crate) fn high_contrast() -> bool {
    NSWorkspace::sharedWorkspace().accessibilityDisplayShouldIncreaseContrast()
}

/// "Invert colours".
pub(crate) fn inverted_colors() -> bool {
    NSWorkspace::sharedWorkspace().accessibilityDisplayShouldInvertColors()
}

/// "Reduce transparency".
pub(crate) fn reduced_transparency() -> bool {
    NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceTransparency()
}

/// Whether "reduce motion" is off.
pub(crate) fn animations_enabled() -> bool {
    !NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

/// Seconds since the user last touched the keyboard, the mouse or the trackpad.
pub(crate) fn idle_seconds() -> u64 {
    const SESSION: i32 = 0;
    const ANY_INPUT: u32 = u32::MAX;
    // SAFETY: the call takes two numbers.
    unsafe { CGEventSourceSecondsSinceLastEventType(SESSION, ANY_INPUT) as u64 }
}

/// Whether the screen is locked.
pub(crate) fn screen_locked() -> bool {
    // SAFETY: the call answers a dictionary this function owns, or null outside a login session.
    let session = unsafe { Retained::from_raw(CGSessionCopyCurrentDictionary()) };
    session
        .and_then(|session| session.objectForKey(ns_string!("CGSSessionScreenIsLocked")))
        .and_then(|locked| locked.downcast::<NSNumber>().ok())
        .is_some_and(|locked| locked.boolValue())
}

/// Whether the machine runs on its battery.
pub(crate) fn on_battery() -> bool {
    // SAFETY: the snapshot is this function's to release; the type is a constant that it does not
    // own, read before the release.
    unsafe {
        let snapshot = IOPSCopyPowerSourcesInfo();
        if snapshot.is_null() {
            return false;
        }
        let source = IOPSGetProvidingPowerSourceType(snapshot);
        let battery = (source.as_ref()).is_some_and(|source| source.to_string() == "Battery Power");
        CFRelease(snapshot);
        battery
    }
}

/// `powerMonitor.getCurrentThermalState()`.
pub(crate) fn thermal_state() -> &'static str {
    match NSProcessInfo::processInfo().thermalState() {
        NSProcessInfoThermalState::Nominal => "nominal",
        NSProcessInfoThermalState::Fair => "fair",
        NSProcessInfoThermalState::Serious => "serious",
        NSProcessInfoThermalState::Critical => "critical",
        _ => "unknown",
    }
}

/// The power assertion in force, and what it keeps from happening.
static AWAKE: Mutex<Option<(Block, u32)>> = Mutex::new(None);

/// Keeps the system, or the display too, awake for as long as any of `blocks` is in force. The
/// system drops the assertion of a process that ends.
pub(crate) fn keep_awake(blocks: &[Block]) {
    let wanted = [Block::DisplaySleep, Block::AppSuspension]
        .into_iter()
        .find(|block| blocks.contains(block));
    let mut held = AWAKE.lock().unwrap_or_else(|p| p.into_inner());
    if held.map(|(block, _)| block) == wanted {
        return;
    }
    // The new one is taken before the old is let go, so there is no moment without either.
    let new = wanted.and_then(|block| Some((block, assert_awake(block)?)));
    if let Some((_, old)) = std::mem::replace(&mut *held, new) {
        // SAFETY: the id is that of an assertion this process made and has not released.
        unsafe { IOPMAssertionRelease(old) };
    }
}

fn assert_awake(block: Block) -> Option<u32> {
    const ON: u32 = 255;
    let kind = match block {
        Block::AppSuspension => ns_string!("NoIdleSleepAssertion"),
        Block::DisplaySleep => ns_string!("NoDisplaySleepAssertion"),
    };
    let mut id = 0;
    // SAFETY: the strings outlive the call, which writes the id of the assertion it made.
    let made = unsafe { IOPMAssertionCreateWithName(kind, ON, ns_string!("Electron"), &mut id) };
    (made == 0).then_some(id)
}

/// The accent colour as `RRGGBBAA`.
pub(crate) fn accent_color() -> String {
    srgb(NSColor::controlAccentColor, false)[1..].to_owned()
}

/// A colour of `systemPreferences.getColor` as `#RRGGBBAA`, for a dark or a light app.
pub(crate) fn system_color(color: SystemColor, dark: bool) -> String {
    let color = match color.name() {
        "control-background" => NSColor::controlBackgroundColor,
        "control-text" => NSColor::controlTextColor,
        "disabled-control-text" => NSColor::disabledControlTextColor,
        "find-highlight" => NSColor::findHighlightColor,
        "grid" => NSColor::gridColor,
        "header-text" => NSColor::headerTextColor,
        "highlight" => NSColor::highlightColor,
        "keyboard-focus-indicator" => NSColor::keyboardFocusIndicatorColor,
        "label" => NSColor::labelColor,
        "link" => NSColor::linkColor,
        "placeholder-text" => NSColor::placeholderTextColor,
        "quaternary-label" => NSColor::quaternaryLabelColor,
        "scrubber-textured-background" => NSColor::scrubberTexturedBackgroundColor,
        "secondary-label" => NSColor::secondaryLabelColor,
        "selected-content-background" => NSColor::selectedContentBackgroundColor,
        "selected-control" => NSColor::selectedControlColor,
        "selected-control-text" => NSColor::selectedControlTextColor,
        "selected-menu-item-text" => NSColor::selectedMenuItemTextColor,
        "selected-text" => NSColor::selectedTextColor,
        "selected-text-background" => NSColor::selectedTextBackgroundColor,
        "separator" => NSColor::separatorColor,
        "shadow" => NSColor::shadowColor,
        "tertiary-label" => NSColor::tertiaryLabelColor,
        "text" => NSColor::textColor,
        "text-background" => NSColor::textBackgroundColor,
        "under-page-background" => NSColor::underPageBackgroundColor,
        "unemphasized-selected-content-background" => {
            NSColor::unemphasizedSelectedContentBackgroundColor
        }
        "unemphasized-selected-text" => NSColor::unemphasizedSelectedTextColor,
        "unemphasized-selected-text-background" => NSColor::unemphasizedSelectedTextBackgroundColor,
        "window-background" => NSColor::windowBackgroundColor,
        "window-frame-text" => NSColor::windowFrameTextColor,
        _ => NSColor::controlColor,
    };
    srgb(color, dark)
}

/// A colour of `systemPreferences.getSystemColor` as `#RRGGBBAA`; `None` for a name it has not.
pub(crate) fn named_color(name: &str, dark: bool) -> Option<String> {
    let color = match name {
        "blue" => NSColor::systemBlueColor,
        "brown" => NSColor::systemBrownColor,
        "gray" => NSColor::systemGrayColor,
        "green" => NSColor::systemGreenColor,
        "orange" => NSColor::systemOrangeColor,
        "pink" => NSColor::systemPinkColor,
        "purple" => NSColor::systemPurpleColor,
        "red" => NSColor::systemRedColor,
        "yellow" => NSColor::systemYellowColor,
        _ => return None,
    };
    Some(srgb(color, dark))
}

/// The colour `make` answers, in sRGB. Most system colours have a light and a dark variant, and
/// which one they are is read off the thread's appearance when they are converted.
#[allow(deprecated)] // `performAsCurrentDrawingAppearance:` needs a block for the same effect.
fn srgb(make: impl Fn() -> Retained<NSColor>, dark: bool) -> String {
    autoreleasepool(|_| {
        let name = if dark {
            ns_string!("NSAppearanceNameDarkAqua")
        } else {
            ns_string!("NSAppearanceNameAqua")
        };
        let look = NSAppearance::appearanceNamed(name);
        // SAFETY: the appearance is this thread's alone.
        unsafe { NSAppearance::setCurrentAppearance(look.as_deref()) };
        let color = make().colorUsingColorSpace(&NSColorSpace::sRGBColorSpace());
        // SAFETY: as above.
        unsafe { NSAppearance::setCurrentAppearance(None) };
        let Some(color) = color else {
            return "#000000FF".to_owned();
        };
        let byte = |part: f64| (part.clamp(0., 1.) * 255.).round() as u8;
        format!(
            "#{:02X}{:02X}{:02X}{:02X}",
            byte(color.redComponent()),
            byte(color.greenComponent()),
            byte(color.blueComponent()),
            byte(color.alphaComponent())
        )
    })
}

/// `shell.beep()`.
pub(crate) fn beep() {
    if on_desktop() {
        NSBeep();
    } else {
        // A write that fails has nobody to tell.
        let _ = std::io::Write::write_all(&mut std::io::stderr(), b"\x07");
    }
}

/// Moves the file or folder at `path` to the trash, without asking. Only for an app on the
/// desktop: what a test makes does not belong in the user's trash.
pub(crate) fn move_to_trash(path: &str) -> bool {
    on_desktop()
        && autoreleasepool(|_| {
            let url = NSURL::fileURLWithPath(&NSString::from_str(path));
            NSFileManager::defaultManager()
                .trashItemAtURL_resultingItemURL_error(&url, None)
                .is_ok()
        })
}

/// A box of the system's own, over no window; it returns when the person has read it. AppKit's
/// needs the OS thread, which may not be running yet; this one is any thread's.
pub(crate) fn error_box(title: &str, content: &str) {
    if std::env::var_os("VERVE_NO_SYSTEM_DIALOGS").is_some() {
        return;
    }
    const STOP: usize = 0;
    let none = std::ptr::null();
    let mut response = 0;
    // SAFETY: both texts outlive the call, every other argument may be null, and `response` is
    // what the call writes.
    unsafe {
        CFUserNotificationDisplayAlert(
            0.,
            STOP,
            none,
            none,
            none,
            &NSString::from_str(title),
            &NSString::from_str(content),
            none,
            none,
            none,
            &mut response,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_power_block_is_an_assertion_the_system_lists() {
        let listed = || {
            let out = std::process::Command::new("pmset")
                .args(["-g", "assertions"])
                .output()
                .expect("pmset runs");
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            let ours = format!("pid {}(", std::process::id());
            text.lines()
                .filter(|line| line.contains(&ours))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        keep_awake(&[Block::AppSuspension]);
        assert!(listed().iter().any(|line| line.contains("NoIdleSleep")));
        // The stronger of the two is the one in force, and the weaker is let go.
        keep_awake(&[Block::AppSuspension, Block::DisplaySleep]);
        let now = listed();
        assert!(now.iter().any(|line| line.contains("NoDisplaySleep")));
        assert_eq!(now.len(), 1);
        keep_awake(&[]);
        assert!(listed().is_empty());
    }

    #[test]
    fn a_system_colour_follows_the_theme_it_is_asked_for() {
        let named = |name| SystemColor::named(name).expect("a known name");
        assert_eq!(system_color(named("text-background"), false), "#FFFFFFFF");
        assert_ne!(
            system_color(named("text-background"), true),
            system_color(named("text-background"), false)
        );
        assert_eq!(accent_color().len(), "RRGGBBAA".len());
        assert!(named_color("blue", false).is_some());
        assert!(named_color("mauve", false).is_none());
    }

    #[test]
    fn nothing_a_test_makes_reaches_the_trash() {
        let file = std::env::temp_dir().join(format!("verve-trash-{}", std::process::id()));
        std::fs::write(&file, "stay").expect("a scratch file");
        assert!(!move_to_trash(&file.to_string_lossy()));
        assert!(file.exists());
        std::fs::remove_file(file).expect("the scratch file");
    }
}

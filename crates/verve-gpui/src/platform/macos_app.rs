//! What `app` asks of AppKit as a whole: the Dock icon, the app's place on the desktop, its About
//! panel and the recent documents. All of it runs on the main thread, as the shell's task does.

use std::cell::RefCell;
use std::collections::BTreeMap;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{AnyThread, MainThreadMarker, sel};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSDocumentController, NSMenu};
use objc2_foundation::{NSAttributedString, NSCopying, NSDictionary, NSString, NSURL, ns_string};
use verve_browser_components::dock;
use verve_electron::msg::{AboutPanel, Activation, AppOp};

// The keyboard's secure input is Carbon's: other programs then cannot read what is typed.
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn EnableSecureEventInput() -> i32;
    fn DisableSecureEventInput() -> i32;
}

/// The bounces of the Dock icon that can still be stopped: the main process's number for each, and
/// the system's.
#[derive(Default)]
pub(crate) struct AppState {
    bounces: BTreeMap<u32, isize>,
}

impl AppState {
    /// Does `op` to the app.
    pub(crate) fn apply(&mut self, op: AppOp) {
        let Some(main) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(main);
        match op {
            AppOp::Bounce { id, critical } => {
                if let Some(request) = dock::bounce(critical) {
                    self.bounces.insert(id, request);
                }
            }
            AppOp::CancelBounce(id) => {
                if let Some(request) = self.bounces.remove(&id) {
                    dock::cancel_bounce(request);
                }
            }
            AppOp::Badge(text) => dock::set_badge(&text),
            AppOp::DownloadFinished(path) => dock::download_finished(&path),
            AppOp::DockIcon(image) => {
                // The Dock draws its icons at twice their size on most screens.
                dock::set_icon(image.map(|image| image.to_png(2.)).as_deref());
            }
            AppOp::Activation(activation) => {
                app.setActivationPolicy(match activation {
                    Activation::Regular => NSApplicationActivationPolicy::Regular,
                    Activation::Accessory => NSApplicationActivationPolicy::Accessory,
                    Activation::Prohibited => NSApplicationActivationPolicy::Prohibited,
                });
            }
            AppOp::Hide => app.hide(None),
            AppOp::Unhide => app.unhide(None),
            AppOp::Activate { steal } => activate(&app, steal),
            AppOp::About(panel) => {
                show_about(&app, &panel);
                activate(&app, true);
            }
            AppOp::CharacterPalette => app.orderFrontCharacterPalette(None),
            AppOp::RecentDocument(path) => {
                let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
                NSDocumentController::sharedDocumentController(main).noteNewRecentDocumentURL(&url);
            }
            // SAFETY: the sender of an action may be nil.
            AppOp::ClearRecentDocuments => unsafe {
                NSDocumentController::sharedDocumentController(main).clearRecentDocuments(None);
            },
            // SAFETY: neither call takes anything; the main process sends them in pairs.
            AppOp::SecureInput(on) => unsafe {
                if on {
                    EnableSecureEventInput();
                } else {
                    DisableSecureEventInput();
                }
            },
        }
    }
}

/// Brings the app to the front, over the one in use when it is to `steal` the focus.
fn activate(app: &NSApplication, steal: bool) {
    // Its successor, `activate`, is macOS 14's and never takes the focus from another app.
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(steal);
}

fn show_about(app: &NSApplication, panel: &AboutPanel) {
    let mut keys = Vec::new();
    let mut values: Vec<Retained<AnyObject>> = Vec::new();
    let texts = [
        (ns_string!("ApplicationName"), &panel.application_name),
        (ns_string!("ApplicationVersion"), &panel.application_version),
        (ns_string!("Version"), &panel.version),
        (ns_string!("Copyright"), &panel.copyright),
    ];
    for (key, text) in texts {
        if let Some(text) = text {
            keys.push(key);
            values.push(Retained::into(NSString::from_str(text)));
        }
    }
    if let Some(credits) = &panel.credits {
        let text = NSString::from_str(credits);
        let text = NSAttributedString::initWithString(NSAttributedString::alloc(), &text);
        keys.push(ns_string!("Credits"));
        values.push(Retained::into(text));
    }
    let options = NSDictionary::from_retained_objects(&keys, &values);
    // SAFETY: each key has a value of the type AppKit documents for it.
    unsafe { app.orderFrontStandardAboutPanelWithOptions(&options) };
}

thread_local! {
    /// The menu the app added to its Dock icon's.
    static DOCK_MENU: RefCell<Option<Retained<NSMenu>>> = const { RefCell::new(None) };
}

/// Shows `menu` above the system's own items in the menu of the Dock icon.
pub(crate) fn set_dock_menu(menu: Option<Retained<NSMenu>>) {
    use std::sync::Once;
    static ANSWERS: Once = Once::new();
    ANSWERS.call_once(answer_for_the_dock_menu);
    DOCK_MENU.replace(menu);
}

/// The system asks the delegate for the menu each time; GPUI's answers with one made of its own
/// items, which this shell has none of.
fn answer_for_the_dock_menu() {
    let Some(delegate) = AnyClass::get(c"GPUIApplicationDelegate") else {
        return;
    };
    let answer: extern "C-unwind" fn(_, _, _) -> _ = dock_menu;
    // SAFETY: the class is registered for the life of the process; the function has the type AppKit
    // calls `applicationDockMenu:` with, which the type string (an object for an object, a selector
    // and an object) says.
    unsafe {
        let answer = std::mem::transmute::<
            extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> *mut NSMenu,
            Imp,
        >(answer);
        objc2::ffi::class_replaceMethod(
            std::ptr::from_ref(delegate).cast_mut(),
            sel!(applicationDockMenu:),
            answer,
            c"@@:@".as_ptr(),
        );
    }
}

extern "C-unwind" fn dock_menu(_: *mut AnyObject, _: Sel, _: *mut AnyObject) -> *mut NSMenu {
    DOCK_MENU.with_borrow(|menu| {
        // The system keeps the menu while it is open; a copy stays whole if the app changes its own.
        menu.as_ref().map_or(std::ptr::null_mut(), |menu| {
            Retained::autorelease_ptr(menu.copy())
        })
    })
}
